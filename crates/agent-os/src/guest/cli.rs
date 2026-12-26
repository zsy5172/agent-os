//! `agent` 的用户命令：连接 `cli.sock`，发送一帧请求，原样写出结果。

use std::io::{Read, Write};

use tokio::net::UnixStream;

use crate::protocol::{Frame, Msg, read_frame, write_frame};

pub const HELP: &str = "agent：本机与 Agent OS 宿主之间的接口

  agent reply --to ID           从 stdin 读正文，回复来信 ID
  agent progress --to ID        从 stdin 读正文，发送进度
  agent ask --to ID             从 stdin 读正文，向来信人提问
  agent send ID                 从 stdin 读正文，发消息给另一个实例
                                以上四条的正文也可以写成最后一个参数
  agent peers                   本机上的其他实例：ID、名称、状态、地址、简介
  agent wait                    本次脚本结束后等待新事件
  agent inbox                   最近的来信
  agent attach PATH...          给原生模型附带本机图片（最多 20 个）
  agent attach --id a<N>        再次附带已保存的图片
  agent history --after N       序号大于 N 的会话记录
  agent job list                本次开机的作业：转到后台的脚本，结束时会叫醒你
  agent job read ID [--after N] 作业输出，N 为输出块序号
  agent job cancel ID           停止作业
  agent schedule add --at TIME --message TEXT
  agent schedule add --cron EXPR --tz ZONE --message TEXT
  agent schedule list
  agent schedule remove ID      提醒
  agent backend list            可用的外部后端（Codex）与账号状态
  agent backend start codex [--cwd DIR]
                                从 stdin 读任务，新建受管子会话，输出 sN
  agent backend status sN       子会话状态与当前请求
  agent backend send sN [--steer]
                                从 stdin 读消息：排到下一回合，或追加到当前回合
  agent backend events sN [--after K]
                                子会话的输出与进度
  agent backend interrupt sN    中断当前回合，等待终态
  agent backend resume sN       重新开机后重新绑定子会话
  agent backend close sN        当前回合结束后关闭子会话
  agent reset                   重置本机：结束所有程序，保留 /workspace 和对话
  agent version                 版本

需要宿主的命令在宿主不可用时以 75 退出（请求没有发出），连接中断时以 76 退出
（结果未知）。发消息的命令先在 stderr 写出 [key KEY]；以 76 退出时带 --key KEY
重试同一条命令，宿主不会重复投递。
";

/// 这些命令从 stdin 读取正文。
fn reads_stdin(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(
        a.as_slice(),
        ["reply" | "progress" | "ask" | "send", ..]
            | ["admin", "prompt", "set", ..]
            | ["admin", "memory", "write", ..]
            | ["backend", "start" | "send", ..]
    )
}

/// 正文写成参数的写法：`agent reply --to m1 '正文'`、`agent send ID '正文'`。取出正文，
/// 参数里不再有它；多出不止一个参数时不猜，留给宿主报用法错误。
fn take_body(args: &mut Vec<String>) -> Option<Vec<u8>> {
    let targets = match args.first().map(String::as_str) {
        Some("reply" | "progress" | "ask") => 0,
        Some("send") => 1,
        _ => return None,
    };
    let mut rest = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--json" {
            i += 1;
        } else if args[i].starts_with("--") {
            i += 2;
        } else {
            rest.push(i);
            i += 1;
        }
    }
    (rest.len() == targets + 1).then(|| args.remove(rest[targets]).into_bytes())
}

/// 修改类命令（17）：没有 `--key` 时由 CLI 生成。
fn mutating(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(
        a.as_slice(),
        ["reply" | "progress" | "ask" | "send", ..]
            | [
                "admin",
                "create" | "start" | "stop" | "restart" | "reset" | "archive",
                ..
            ]
            | ["admin", "config" | "prompt", "set", ..]
            | ["admin", "job", "cancel", ..]
            | ["admin", "memory", "write" | "delete" | "tidy", ..]
            | ["admin", "peers", "resume", ..]
            | ["admin", "node", "invite", ..]
    )
}

/// `k` 加 16 个随机字符。
pub fn new_key() -> String {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut buf = [0u8; 16];
    rand::fill(&mut buf[..]);
    let body: String = buf
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect();
    format!("k{body}")
}

/// 改写后的参数、stdin 和 CLI 生成的键。
pub type Prepared = (Vec<String>, Vec<u8>, Option<String>);

/// 发送前的准备：生成幂等键、读 stdin、把 `--prompt-file` 改为经 stdin 发送。
/// 返回改写后的参数、stdin 和生成的键。
pub fn prepare(
    mut args: Vec<String>,
    read_stdin: impl FnOnce() -> std::io::Result<Vec<u8>>,
) -> Result<Prepared, String> {
    let mut stdin = Vec::new();
    if args.first().map(String::as_str) == Some("admin")
        && args.get(1).map(String::as_str) == Some("create")
        && let Some(i) = args.iter().position(|a| a == "--prompt-file")
    {
        let Some(path) = args.get(i + 1).cloned() else {
            return Err("--prompt-file 需要一个路径".into());
        };
        stdin = std::fs::read(&path).map_err(|e| format!("无法读取 {path}：{e}"))?;
        args.splice(i..i + 2, ["--prompt-stdin".to_string()]);
    } else if let Some(body) = take_body(&mut args) {
        stdin = body;
    } else if reads_stdin(&args) {
        stdin = read_stdin().map_err(|e| format!("无法读取 stdin：{e}"))?;
    }
    let mut key = None;
    if mutating(&args) && !args.iter().any(|a| a == "--key") {
        let k = new_key();
        args.push("--key".into());
        args.push(k.clone());
        key = Some(k);
    }
    Ok((args, stdin, key))
}

async fn attach_call(
    path: &std::path::Path,
    job: Option<String>,
    args: Vec<String>,
    bytes: Vec<u8>,
) -> std::io::Result<i32> {
    let mut s = UnixStream::connect(path).await?;
    write_frame(&mut s, &Frame::with(Msg::Cli { args, job }, bytes)).await?;
    let Some(Frame {
        msg: Msg::CliOut { code, stderr },
        payload,
    }) = read_frame(&mut s).await?
    else {
        return Err(std::io::Error::other("daemon 没有回应"));
    };
    std::io::stdout().write_all(&payload)?;
    std::io::stderr().write_all(stderr.as_bytes())?;
    Ok(code)
}

async fn attach(args: &[String]) -> std::io::Result<i32> {
    let socket = super::run_dir().join("cli.sock");
    let job = std::env::var("AGENT_JOB").ok();
    let call = |mut args: Vec<String>, bytes| {
        args.insert(0, "attach".into());
        attach_call(&socket, job.clone(), args, bytes)
    };
    if let [flag, id] = args
        && flag == "--id"
    {
        return call(vec!["id".into(), id.clone()], Vec::new()).await;
    }
    if args.is_empty() || args.len() > 20 || args.iter().any(|a| a.starts_with("--")) {
        eprintln!("用法：agent attach PATH... | agent attach --id a<N>");
        return Ok(2);
    }
    let code = call(vec!["check".into()], Vec::new()).await?;
    if code != 0 {
        return Ok(code);
    }
    let mut failed = false;
    for arg in args {
        let (bytes, _) = match crate::media::normalize(std::path::Path::new(arg)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("agent attach {}: {e}", crate::render::escape(arg));
                failed = true;
                continue;
            }
        };
        let token = new_key();
        let code = call(
            vec![
                "begin".into(),
                token.clone(),
                arg.clone(),
                bytes.len().to_string(),
            ],
            Vec::new(),
        )
        .await?;
        if code != 0 {
            if code == 75 || code == 76 {
                return Ok(code);
            }
            failed = true;
            continue;
        }
        let mut ok = true;
        for (i, part) in bytes.chunks(crate::media::CHUNK).enumerate() {
            let code = call(
                vec![
                    "part".into(),
                    token.clone(),
                    (i * crate::media::CHUNK).to_string(),
                ],
                part.to_vec(),
            )
            .await?;
            if code != 0 {
                if code == 75 || code == 76 {
                    return Ok(code);
                }
                ok = false;
                break;
            }
        }
        if ok {
            let code = call(vec!["finish".into(), token], Vec::new()).await?;
            if code == 75 || code == 76 {
                return Ok(code);
            }
            ok = code == 0;
        }
        failed |= !ok;
    }
    Ok(i32::from(failed))
}

pub fn main(args: Vec<String>) -> i32 {
    if args.first().is_some_and(|a| a == "attach") {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("agent: {e}");
                return 1;
            }
        };
        return match rt.block_on(attach(&args[1..])) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("agent: 无法连接本机 daemon：{e}");
                1
            }
        };
    }
    let (args, stdin, key) = match prepare(args, || {
        let mut buf = Vec::new();
        std::io::stdin().read_to_end(&mut buf).map(|_| buf)
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("agent: {e}");
            return 2;
        }
    };
    if let Some(k) = &key {
        eprintln!("[key {k}]");
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("agent: {e}");
            return 1;
        }
    };
    let path = super::run_dir().join("cli.sock");
    let job = std::env::var("AGENT_JOB").ok();
    let res = rt.block_on(async move {
        let mut s = UnixStream::connect(&path).await?;
        write_frame(&mut s, &Frame::with(Msg::Cli { args, job }, stdin)).await?;
        read_frame(&mut s).await
    });
    match res {
        Ok(Some(Frame {
            msg: Msg::CliOut { code, stderr },
            payload,
        })) => {
            let _ = std::io::stdout().write_all(&payload);
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().write_all(stderr.as_bytes());
            code
        }
        Ok(_) => {
            eprintln!("agent: daemon 没有回应");
            1
        }
        Err(e) => {
            eprintln!("agent: 无法连接本机 daemon：{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn adds_key_to_mutating_commands_only() {
        let (args, stdin, key) = prepare(v(&["send", "inst-a"]), || Ok(b"hi".to_vec())).unwrap();
        let k = key.unwrap();
        assert_eq!(k.len(), 17);
        assert!(k.starts_with('k'));
        assert_eq!(args, v(&["send", "inst-a", "--key", &k]));
        assert_eq!(stdin, b"hi");

        let (args, _, key) = prepare(v(&["admin", "list"]), || unreachable!()).unwrap();
        assert!(key.is_none());
        assert_eq!(args, v(&["admin", "list"]));

        let (args, _, key) =
            prepare(v(&["reply", "--to", "m1", "--key", "x"]), || Ok(vec![])).unwrap();
        assert!(key.is_none());
        assert_eq!(args, v(&["reply", "--to", "m1", "--key", "x"]));

        let (_, _, key) =
            prepare(v(&["admin", "memory", "tidy", "inst-a"]), || unreachable!()).unwrap();
        assert!(key.is_some());
    }

    #[test]
    fn body_can_be_the_last_argument() {
        for (given, want) in [
            (
                vec!["reply", "--to", "m1", "好的"],
                vec!["reply", "--to", "m1"],
            ),
            (vec!["ask", "好的", "--to", "m1"], vec!["ask", "--to", "m1"]),
            (
                vec!["send", "--json", "inst-a", "好的"],
                vec!["send", "--json", "inst-a"],
            ),
        ] {
            let (mut args, stdin, _) = prepare(v(&given), || unreachable!()).unwrap();
            args.truncate(want.len());
            assert_eq!((args, stdin), (v(&want), "好的".as_bytes().to_vec()));
        }
        // 没加引号的多个词不猜。
        let given = v(&["reply", "--to", "m1", "a", "b"]);
        let (args, stdin, _) = prepare(given.clone(), || Ok(b"in".to_vec())).unwrap();
        assert_eq!((&args[..5], stdin), (&given[..], b"in".to_vec()));
    }

    #[test]
    fn prompt_file_is_sent_as_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.md");
        std::fs::write(&p, "你是新闻助手").unwrap();
        let (args, stdin, key) = prepare(
            v(&[
                "admin",
                "create",
                "--name",
                "新闻",
                "--prompt-file",
                p.to_str().unwrap(),
            ]),
            || unreachable!(),
        )
        .unwrap();
        let k = key.unwrap();
        assert_eq!(
            args,
            v(&[
                "admin",
                "create",
                "--name",
                "新闻",
                "--prompt-stdin",
                "--key",
                &k
            ])
        );
        assert_eq!(stdin, "你是新闻助手".as_bytes());
    }
}
