//! 实例内程序 `agent` 的实现：`agent daemon`（systemd 服务）、`agent bridge` 和用户命令。
//! 见 `docs/implementation/runtime.md` 的“实例内：agent”。

pub mod bridge;
pub mod call;
pub mod cli;
pub mod daemon;
mod jobs;
pub mod vsock;

use std::path::PathBuf;

/// 实例内控制目录的默认位置。
pub const RUN_DIR: &str = "/run/agent-os";
/// 测试和开发时用这个环境变量指定控制目录。
pub const RUN_DIR_ENV: &str = "AGENT_OS_RUN_DIR";

pub fn run_dir() -> PathBuf {
    std::env::var_os(RUN_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(RUN_DIR))
}

/// 信号编号对应的名称，例如 `SIGKILL`。
pub fn signal_name(n: i32) -> String {
    let name = match n {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        31 => "SIGSYS",
        _ => return format!("SIG{n}"),
    };
    name.to_string()
}

/// 只接受与本进程有效 UID 相同的对端（实例内即 root），见 05。
pub fn peer_allowed(stream: &tokio::net::UnixStream) -> bool {
    match rustix::net::sockopt::socket_peercred(stream) {
        Ok(cred) => cred.uid == rustix::process::geteuid(),
        Err(_) => false,
    }
}
