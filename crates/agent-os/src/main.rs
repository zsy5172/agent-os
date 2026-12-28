use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};

use agent_os::config::DEFAULT_CONFIG_PATH;

#[derive(Parser)]
#[command(name = "agent-os", version = agent_os::node::version(), about = "Agent OS 宿主服务")]
struct Cli {
    /// 配置文件路径
    #[arg(long, global = true, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 运行宿主服务（默认）
    Serve,
    /// 备份一个已停用实例的工作区和系统目录
    Backup {
        /// 实例 ID
        #[arg(long)]
        instance: String,
        /// 输出文件，以 .zst 结尾时压缩；已存在时拒绝
        #[arg(long)]
        out: PathBuf,
        /// 只备份 workspace 或 system
        #[arg(long, value_parser = parse_part)]
        only: Option<agent_os::backup::Part>,
    },
    /// 从备份恢复一个已停用实例的工作区和系统目录
    Restore {
        /// 实例 ID
        #[arg(long)]
        instance: String,
        /// 备份文件
        #[arg(long)]
        from: PathBuf,
        /// 只恢复 workspace 或 system
        #[arg(long, value_parser = parse_part)]
        only: Option<agent_os::backup::Part>,
    },
    /// 确定性回放一个用例（A20，见 docs/implementation/replay.md）。不读取配置文件
    Replay {
        /// 用例文件
        case: PathBuf,
        /// 与这份期望轨迹比较，不同时以 1 退出
        #[arg(long)]
        expect: Option<PathBuf>,
        /// 把轨迹写到这个文件（不写时打印到标准输出）
        #[arg(long)]
        write: Option<PathBuf>,
    },
    /// 管理端工具
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
    /// 执行节点（19）：加入 Main、保持连接、退出。只读取配置文件的 [runtime]
    Node {
        #[command(subcommand)]
        cmd: NodeCmd,
    },
}

#[derive(Subcommand)]
enum NodeCmd {
    /// 用邀请加入 Main。默认以不回显的提示读取邀请
    Join {
        /// 从标准输入读取第一行作为邀请
        #[arg(long)]
        stdin: bool,
        /// 不启用 agent-os-node.service
        #[arg(long)]
        no_service: bool,
    },
    /// 连接 Main 并保持会话（由 agent-os-node.service 运行）
    Serve,
    /// 退出 Main，删除绑定和身份
    Leave {
        /// 停止节点上的受管实例
        #[arg(long)]
        stop: bool,
        /// 不停用 agent-os-node.service
        #[arg(long)]
        no_service: bool,
    },
    /// 把一个 Main 地址放到已保存列表的最前面
    SetEndpoint {
        /// host:port 或 wss://host[:port]/path
        endpoint: String,
    },
}

#[derive(Subcommand)]
enum AdminCmd {
    /// 生成管理员密码的 Argon2id 哈希，写入配置文件的 password_hash
    HashPassword {
        /// 从标准输入读取一行密码，不回显提示，用于脚本
        #[arg(long)]
        stdin: bool,
    },
    /// 显示管理端证书的 SHA-256 指纹
    TlsFingerprint,
    /// 管理 Web Push
    Push {
        #[command(subcommand)]
        cmd: PushCmd,
    },
}

#[derive(Subcommand)]
enum PushCmd {
    /// Main 停止后原子轮换密钥，旧的设备订阅需要续订
    RotateKeys,
}

fn parse_part(s: &str) -> Result<agent_os::backup::Part, String> {
    agent_os::backup::Part::parse(s).ok_or_else(|| "只能是 workspace 或 system".into())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let res = match cli.cmd.unwrap_or(Cmd::Serve) {
        Cmd::Serve => serve(cli.config),
        Cmd::Backup {
            instance,
            out,
            only,
        } => agent_os::backup::run_backup(&cli.config, &instance, &out, only),
        Cmd::Restore {
            instance,
            from,
            only,
        } => agent_os::backup::run_restore(&cli.config, &instance, &from, only),
        Cmd::Replay {
            case,
            expect,
            write,
        } => agent_os::replay::run_cli(&case, expect.as_deref(), write.as_deref()),
        Cmd::Admin {
            cmd: AdminCmd::HashPassword { stdin },
        } => hash_password(stdin),
        Cmd::Admin {
            cmd: AdminCmd::TlsFingerprint,
        } => agent_os::service::print_fingerprint(&cli.config),
        Cmd::Admin {
            cmd: AdminCmd::Push {
                cmd: PushCmd::RotateKeys,
            },
        } => agent_os::service::rotate_push_keys(&cli.config).map(|()| {
            println!("Web Push 密钥已更换。已开启设备下次登录后续订。");
        }),
        Cmd::Node { cmd } => node(&cli.config, cmd),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<agent_os::node::agent::Rejected>()
                .is_some() =>
        {
            eprintln!("错误：{e:#}");
            ExitCode::from(agent_os::node::agent::EXIT_REJECTED)
        }
        Err(e) => {
            eprintln!("错误：{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn serve(config: PathBuf) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let runtime = rt.block_on(agent_os::service::run(&config))?;
    stopped(rt, &runtime);
    Ok(())
}

/// 收到停止信号后：先结束服务自己的任务，让它们看不到实例关机，再处理宿主关机的情况。
fn stopped(rt: tokio::runtime::Runtime, cfg: &agent_os::config::RuntimeConfig) {
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    agent_os::supervisor::poweroff::on_exit(cfg);
}

fn node(config: &std::path::Path, cmd: NodeCmd) -> anyhow::Result<()> {
    use agent_os::node::agent::{self as node, NodeEnv, SERVICE};
    let env = NodeEnv::new(node::load_runtime(config)?);
    let rt = tokio::runtime::Runtime::new()?;
    match cmd {
        NodeCmd::Join { stdin, no_service } => {
            let text = if stdin {
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line
            } else {
                rpassword::prompt_password("邀请：")?
            };
            rt.block_on(node::join(&env, &text))?;
            if no_service {
                return Ok(());
            }
            if node::can_manage_service() {
                node::systemctl(&["enable", "--now", SERVICE])?;
                println!("已启用并启动 {SERVICE}。");
            } else {
                println!("请启动节点服务：sudo systemctl enable --now {SERVICE}");
            }
            Ok(())
        }
        NodeCmd::Serve => {
            rt.block_on(async {
                use tokio::signal::unix::{SignalKind, signal};
                let mut term = signal(SignalKind::terminate())?;
                let mut int = signal(SignalKind::interrupt())?;
                // 收到信号后先写完 U 盘，这时硬件流还接着（24）。
                let quit = async {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                    let flush = tokio::task::spawn_blocking(agent_os::hardware::storage::flush_all);
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), flush).await;
                };
                tokio::select! {
                    r = node::serve(&env) => return r,
                    _ = quit => {}
                }
                // 正常退出：GPIO 输出先置为安全值（24）。
                agent_os::hardware::gpio::make_all_safe();
                Ok(())
            })?;
            stopped(rt, &env.rt);
            Ok(())
        }
        NodeCmd::Leave { stop, no_service } => {
            if env.binding()?.is_none() {
                anyhow::bail!("这台机器没有加入 Main");
            }
            if !no_service && node::can_manage_service() {
                node::systemctl(&["disable", "--now", SERVICE])?;
            }
            if stop {
                rt.block_on(node::stop_instances(&env))?;
            }
            let notified = rt.block_on(node::leave(&env))?;
            if notified {
                println!("已通知 Main 并删除本机的绑定和身份。");
            } else {
                println!(
                    "没能联系上 Main，已删除本机的绑定和身份。请在 Main 的节点页撤销这个节点。"
                );
            }
            Ok(())
        }
        NodeCmd::SetEndpoint { endpoint } => {
            let b = node::set_endpoint(&env, &endpoint)?;
            println!("已保存，地址列表：{}", b.endpoints.join(", "));
            Ok(())
        }
    }
}

fn hash_password(stdin: bool) -> anyhow::Result<()> {
    let password = if stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\n', '\r']).to_string()
    } else {
        let a = rpassword::prompt_password("新密码：")
            .context("没有终端可以输入，用 --stdin 从标准输入读一行密码")?;
        let b = rpassword::prompt_password("再输入一次：")?;
        if a != b {
            anyhow::bail!("两次输入不一致");
        }
        a
    };
    if password.is_empty() {
        anyhow::bail!("密码不能为空");
    }
    println!("{}", agent_os::admin::hash_password(&password)?);
    Ok(())
}
