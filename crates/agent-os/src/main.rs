use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use agent_os::config::DEFAULT_CONFIG_PATH;

#[derive(Parser)]
#[command(name = "agent-os", version, about = "Agent OS 宿主服务")]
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
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("错误：{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn serve(config: PathBuf) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(agent_os::service::run(&config))
}

fn hash_password(stdin: bool) -> anyhow::Result<()> {
    let password = if stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\n', '\r']).to_string()
    } else {
        let a = rpassword::prompt_password("新密码：")?;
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
