//! 实例内程序 `agent`：`agent daemon` 由 systemd 启动，容器里的 `agent bridge` 是
//! 宿主经 `runc exec` 启动的转发器，其余子命令是 CLI。

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("daemon") => agent_os::guest::daemon::main(&args[1..]),
        Some("bridge") => agent_os::guest::bridge::main(&args[1..]),
        // 节点核对工具时用（nodes.md 的“协议版本”）。
        Some("protocol") => {
            println!(
                "{} {}",
                agent_os::protocol::VERSION_MIN,
                agent_os::protocol::VERSION_MAX
            );
            0
        }
        Some("call") => agent_os::guest::call::main(&args[1..]),
        _ => agent_os::guest::cli::main(args),
    };
    std::process::exit(code);
}
