//! 实例内程序 `agent`：`agent init` 是 PID 1，`agent bridge` 是宿主经
//! `runsc exec` 启动的转发器，其余子命令是 CLI。

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("init") => agent_os::guest::init::main(&args[1..]),
        Some("bridge") => agent_os::guest::bridge::main(&args[1..]),
        _ => agent_os::guest::cli::main(args),
    };
    std::process::exit(code);
}
