//! `agent` 的用户命令：连接 `cli.sock`，发送一帧请求，原样写出结果。

use std::io::{Read, Write};

use tokio::net::UnixStream;

use crate::protocol::{Frame, MAX_FRAME, Msg, read_frame, write_frame};

pub const HELP: &str = "agent：本机与 Agent OS 宿主之间的接口

  agent reply --to ID           从 stdin 读正文，回复来信 ID
  agent progress --to ID        从 stdin 读正文，发送进度
  agent ask --to ID             从 stdin 读正文，向来信人提问
  agent send ID                 从 stdin 读正文，发消息给另一个实例
  agent peers                   本机上的其他实例：ID、名称、状态、地址、简介
  agent port open PORT [--as PORT2] [--name N]
                                让用户的浏览器能打开本机 PORT 上的网页，输出网址。程序要监听
                                0.0.0.0；用户登录管理页后才能打开，实例里打不开。网址用同一个
                                端口号，不能用时会说明原因，再用 --as 换一个 1025 以上的
  agent port list               申请过的网址
  agent port close PORT         收回
  agent call                    用本机的麦克风和音箱让用户直接跟你说话，也有唤醒词程序，
                                见 agent call --help
  agent wait                    本次脚本结束后等待新事件
  agent notify                  从 stdin 读正文，叫醒你自己：给后台程序用，等到了事情就执行它
  agent inbox                   最近的来信
  agent attach PATH...          把本机的图片、音频或 PDF 交给模型（最多 20 个，看模型支持哪些）
  agent attach --id a<N>        再次附带已保存的附件
  agent history --after N       序号大于 N 的会话记录
  agent job list                本次开机的作业：转到后台的脚本，结束时会叫醒你
  agent job read ID [--after N] 作业输出，N 为输出块序号
  agent job cancel ID           停止作业；已经结束的，停掉它留在后台的程序
  agent schedule add --at TIME --message TEXT
  agent schedule add --cron EXPR --tz ZONE --message TEXT
  agent schedule list
  agent schedule remove ID      提醒
  agent backend list            可用的外部后端（Codex）与账号状态
  agent backend start codex [--cwd DIR]
                                从 stdin 读任务，新建受管子会话，输出 sN；回合结束会叫醒你，
                                不用反复查状态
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

/// `agent notify` 在宿主不可用时最多重试多久（自定）。
const NOTIFY_RETRY: std::time::Duration = std::time::Duration::from_secs(600);

/// 这些命令从 stdin 读取正文。
fn reads_stdin(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(
        a.as_slice(),
        ["reply" | "progress" | "ask" | "send" | "notify", ..]
            | ["admin", "prompt", "set", ..]
            | ["admin", "memory", "write", ..]
            | ["backend", "start" | "send", ..]
    )
}

/// 正文写成了参数：`agent reply --to m1 "正文"`、`agent send ID "正文"`。不接受这种
/// 写法，双引号里的反引号和 `$` 会先被 Shell 执行。报错里给出正确写法。
fn body_as_argument(args: &[String]) -> Option<String> {
    let targets = match args.first().map(String::as_str) {
        Some("reply" | "progress" | "ask") => 0,
        Some("send") => 1,
        Some("notify") if args.len() > 1 => {
            return Some(
                "没有发出：正文要从 stdin 读，不能写成参数。写法：\nagent notify <<'EOF'\n正文\nEOF"
                    .into(),
            );
        }
        _ => return None,
    };
    let mut rest = 0;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--json" {
            i += 1;
        } else if args[i].starts_with("--") {
            i += 2;
        } else {
            rest += 1;
            i += 1;
        }
    }
    let to = if targets == 1 { "ID" } else { "--to ID" };
    (rest > targets).then(|| {
        format!(
            "没有发出：正文要从 stdin 读，不能写成参数。写法：\nagent {} {to} <<'EOF'\n正文\nEOF",
            args[0]
        )
    })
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
    } else if let Some(usage) = body_as_argument(&args) {
        return Err(usage);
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
) -> std::io::Result<(i32, Vec<u8>)> {
    let mut s = UnixStream::connect(path).await?;
    write_frame(&mut s, &Frame::with(Msg::Cli { args, job }, bytes)).await?;
    let Some(Frame {
        msg: Msg::CliOut { code, stderr },
        payload,
    }) = read_frame(&mut s).await?
    else {
        return Err(std::io::Error::other("daemon 没有回应"));
    };
    std::io::stderr().write_all(stderr.as_bytes())?;
    Ok((code, payload))
}

async fn attach(args: &[String]) -> std::io::Result<i32> {
    let socket = super::run_dir().join("cli.sock");
    let job = std::env::var("AGENT_JOB").ok();
    let ask = |mut args: Vec<String>, bytes| {
        args.insert(0, "attach".into());
        attach_call(&socket, job.clone(), args, bytes)
    };
    let call = async |args, bytes| {
        let (code, out) = ask(args, bytes).await?;
        std::io::stdout().write_all(&out)?;
        std::io::Result::Ok(code)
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
    let (code, limits) = ask(vec!["limits".into()], Vec::new()).await?;
    if code != 0 {
        return Ok(code);
    }
    let accepts: crate::media::Accepts =
        serde_json::from_slice(&limits).map_err(std::io::Error::other)?;
    let mut failed = false;
    for arg in args {
        let path = std::path::Path::new(arg);
        let ready = crate::media::prepare(path, &accepts)
            .and_then(|p| Ok((p.bytes, serde_json::to_string(&p.meta)?)));
        let (bytes, meta) = match ready {
            Ok(v) => v,
            Err(e) => {
                eprintln!("agent attach {}: {e:#}", crate::render::escape(arg));
                failed = true;
                continue;
            }
        };
        let token = new_key();
        let code = call(
            vec![
                "begin".into(),
                token.clone(),
                std::path::absolute(path)?.to_string_lossy().into_owned(),
                bytes.len().to_string(),
                meta,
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
    if stdin.len() > MAX_FRAME - 64 * 1024 {
        eprintln!("agent: 正文太长，最多 960 KiB。大的内容写成文件，正文里给出路径");
        return 2;
    }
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
    // 叫醒自己的后台程序往往只执行一次：宿主暂时不可用（请求没有发出）时等它回来再发。
    let deadline = std::time::Instant::now() + NOTIFY_RETRY;
    let retry = args.first().is_some_and(|a| a == "notify");
    let res = rt.block_on(async move {
        loop {
            let mut s = UnixStream::connect(&path).await?;
            let msg = Msg::Cli {
                args: args.clone(),
                job: job.clone(),
            };
            write_frame(&mut s, &Frame::with(msg, stdin.clone())).await?;
            let r = read_frame(&mut s).await?;
            let down = matches!(
                &r,
                Some(Frame {
                    msg: Msg::CliOut { code: 75, .. },
                    ..
                })
            );
            if !(retry && down) || std::time::Instant::now() >= deadline {
                return Ok::<_, std::io::Error>(r);
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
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
    fn body_as_argument_is_refused_with_the_right_form() {
        let e = prepare(v(&["notify", "门铃响了"]), || Ok(Vec::new())).unwrap_err();
        assert!(e.contains("agent notify <<'EOF'"), "{e}");
        let (_, stdin, key) = prepare(v(&["notify"]), || Ok(b"x".to_vec())).unwrap();
        assert_eq!((stdin.as_slice(), key), (&b"x"[..], None));
        for given in [
            vec!["reply", "--to", "m1", "好的"],
            vec!["ask", "好的", "--to", "m1"],
            vec!["send", "--json", "inst-a", "好的"],
        ] {
            let e = prepare(v(&given), || unreachable!()).unwrap_err();
            assert!(
                e.contains(&format!("agent {}", given[0])) && e.contains("<<'EOF'"),
                "{e}"
            );
        }
        assert!(prepare(v(&["send", "inst-a"]), || Ok(vec![])).is_ok());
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
