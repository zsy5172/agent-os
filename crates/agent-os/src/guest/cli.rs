//! `agent` 的用户命令：连接 `cli.sock`，发送一帧请求，原样写出结果。

use std::io::{Read, Write};

use tokio::net::UnixStream;

use crate::protocol::{Frame, Msg, read_frame, write_frame};

pub const HELP: &str = "agent：本机与 Agent OS 宿主之间的接口

  agent reply --to ID           从 stdin 读正文，回复来信 ID
  agent progress --to ID        从 stdin 读正文，发送进度
  agent ask --to ID             从 stdin 读正文，向来信人提问
  agent wait                    本次脚本结束后等待新事件
  agent inbox                   最近的来信
  agent history --after N       序号大于 N 的会话记录
  agent job start [--restart] -- PROGRAM ARG...
                                启动后台作业；--restart 退出后自动重启
  agent job list                本次启动的作业
  agent job read ID [--after N] 作业输出，N 为输出块序号
  agent job cancel ID           停止作业并取消自动重启
  agent schedule add --at TIME --message TEXT
  agent schedule add --cron EXPR --tz ZONE --message TEXT
  agent schedule list
  agent schedule remove ID      提醒
  agent reset                   重置本机：结束所有程序，保留 /workspace 和对话
  agent version                 版本

需要宿主的命令在宿主不可用时以 75 退出（请求没有发出），连接中断时以 76 退出
（结果未知，不要自动重试）。
";

/// 这些命令从 stdin 读取正文。
fn reads_stdin(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("reply" | "progress" | "ask")
    )
}

pub fn main(args: Vec<String>) -> i32 {
    let mut stdin = Vec::new();
    if reads_stdin(&args)
        && let Err(e) = std::io::stdin().read_to_end(&mut stdin)
    {
        eprintln!("agent: 无法读取 stdin：{e}");
        return 1;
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
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string());
    let res = rt.block_on(async move {
        let mut s = UnixStream::connect(&path).await?;
        write_frame(&mut s, &Frame::with(Msg::Cli { args, job, cwd }, stdin)).await?;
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
            eprintln!("agent: init 没有回应");
            1
        }
        Err(e) => {
            eprintln!("agent: 无法连接本机 init：{e}");
            1
        }
    }
}
