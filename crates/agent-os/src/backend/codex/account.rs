//! 账号进程（13）：每账号一个宿主上的 `codex app-server`。
//!
//! 准备目录与生成的配置，以账号的系统用户启动进程，初始化、核对版本与生效配置，
//! 读取登录状态；登录（ChatGPT 设备码或官方密钥）与退出。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};

use super::proto;
use crate::backend::jsonrpc::{RpcClient, RpcError};
use crate::config::{CodexConfig, ModelConnection, ProviderKind};
use crate::runtime::store_backend::CodexAccount;

/// 普通请求的等待时间。
pub const RPC_TIMEOUT: Duration = Duration::from_secs(60);

/// 生成的 `config.toml`，与实现文档“生成的配置”一致。
pub const CONFIG_TOML: &str = r#"approval_policy = "never"
sandbox_mode = "danger-full-access"
cli_auth_credentials_store = "file"
check_for_update_on_startup = false
web_search = "disabled"

[features]
memories = false
plugins = false
remote_plugin = false
apps = false
hooks = false
browser_use = false
computer_use = false
image_generation = false
skill_mcp_dependency_install = false
tool_suggest = false
browser_use_external = false
in_app_browser = false
in_app_local_automation = false
daemon_auto_start = false
daemon_updates = false
shell_snapshot = false
workspace_dependencies = false

[memories]
generate_memories = false
use_memories = false

[skills.bundled]
enabled = false
"#;

/// 生成的 `environments.toml`：不提供宿主本地环境。
pub const ENVIRONMENTS_TOML: &str = "include_local = false\n";

/// 设备码验证地址只接受这两个前缀（自定）。
const VERIFICATION_PREFIXES: &[&str] = &["https://auth.openai.com/", "https://chatgpt.com/"];
/// 官方 API 地址。
const OFFICIAL_BASE_URL: &str = "https://api.openai.com/v1";

/// 一个 app-server 进程的标准流。
pub struct AppServerIo {
    pub reader: Box<dyn AsyncRead + Unpin + Send>,
    pub writer: Box<dyn AsyncWrite + Unpin + Send>,
    /// 真实进程；模拟 app-server 没有。
    pub child: Option<Child>,
}

/// 启动账号的 app-server。测试用进程内的模拟实现。
pub trait Spawner: Send + Sync {
    fn spawn(&self, account: &CodexAccount) -> BoxFuture<'static, Result<AppServerIo, String>>;
    /// 不能启动的原因（例如 Runtime 不是 root），管理端显示。
    fn unavailable(&self) -> Option<String> {
        None
    }
    /// 不妨碍启动、但会让 Codex 不能正常工作的问题（例如缺 `codex-code-mode-host`），
    /// 管理端显示。每次调用重新检查。
    fn problem(&self) -> Option<String> {
        None
    }
}

/// 启动 app-server 时的 `PATH`，也用来解析不含 `/` 的 `app_server[0]`。
const APP_SERVER_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// 期望的 `codex-code-mode-host` 路径：配置写明的，或 `app_server[0]` 解开符号链接后
/// 所在目录里的。配置为空字符串时不检查，返回 `None`。
pub fn code_mode_host_path(cfg: &CodexConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.code_mode_host {
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    let prog = cfg.app_server.first()?;
    let exe = if prog.contains('/') {
        PathBuf::from(prog)
    } else {
        APP_SERVER_PATH
            .split(':')
            .map(|d| Path::new(d).join(prog))
            .find(|p| p.is_file())
            .unwrap_or_else(|| Path::new("/usr/local/bin").join(prog))
    };
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(exe.parent()?.join("codex-code-mode-host"))
}

/// `codex-code-mode-host` 不是可执行的普通文件时的说明。
pub fn code_mode_host_problem(cfg: &CodexConfig) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = code_mode_host_path(cfg)?;
    let ok =
        std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    (!ok).then(|| {
        format!(
            "找不到可执行的 codex-code-mode-host（{}），模型不能执行命令。\
             把同一版本的它放在宿主 codex 的同一目录，或在 [codex] code_mode_host 写明路径",
            path.display()
        )
    })
}

/// 账号目录的布局。
#[derive(Debug, Clone)]
pub struct AccountDirs {
    pub root: PathBuf,
    pub home: PathBuf,
    pub codex_home: PathBuf,
    pub tmp: PathBuf,
}

impl AccountDirs {
    pub fn new(accounts_dir: &Path, id: &str) -> Self {
        let root = accounts_dir.join(id);
        Self {
            home: root.join("home"),
            codex_home: root.join("codex"),
            tmp: root.join("tmp"),
            root,
        }
    }
}

/// 真实进程：独立系统用户、独立目录、只保留白名单环境变量。
pub struct ProcessSpawner {
    cfg: CodexConfig,
    /// 以账号的系统用户运行。只能在代码里为测试关闭，配置文件不能选择。
    isolate: bool,
}

impl ProcessSpawner {
    pub fn new(cfg: CodexConfig) -> Self {
        Self { cfg, isolate: true }
    }

    /// 只供测试：不切换系统用户（测试进程不是 root）。
    pub fn without_isolation(cfg: CodexConfig) -> Self {
        Self {
            cfg,
            isolate: false,
        }
    }

    fn prepare(&self, account: &CodexAccount) -> std::io::Result<AccountDirs> {
        use std::os::unix::fs::PermissionsExt;
        let dirs = AccountDirs::new(&self.cfg.accounts_dir, &account.id);
        std::fs::create_dir_all(&self.cfg.accounts_dir)?;
        if self.isolate {
            std::fs::set_permissions(
                &self.cfg.accounts_dir,
                std::fs::Permissions::from_mode(0o711),
            )?;
        }
        for d in [&dirs.root, &dirs.home, &dirs.codex_home, &dirs.tmp] {
            std::fs::create_dir_all(d)?;
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
            if self.isolate {
                let id = account.uid as u32;
                std::os::unix::fs::chown(d, Some(id), Some(id))?;
            }
        }
        // 每次启动前覆盖写入，账号用户只读。
        for (name, text) in [
            ("config.toml", CONFIG_TOML),
            ("environments.toml", ENVIRONMENTS_TOML),
        ] {
            let path = dirs.codex_home.join(name);
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, text)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))?;
        }
        Ok(dirs)
    }
}

/// 当前进程是否为 root。
pub fn running_as_root() -> bool {
    rustix::process::geteuid().is_root()
}

impl Spawner for ProcessSpawner {
    fn unavailable(&self) -> Option<String> {
        (self.isolate && !running_as_root())
            .then(|| "Runtime 不是以 root 运行，无法以账号的系统用户启动 Codex".to_string())
    }

    fn problem(&self) -> Option<String> {
        code_mode_host_problem(&self.cfg)
    }

    fn spawn(&self, account: &CodexAccount) -> BoxFuture<'static, Result<AppServerIo, String>> {
        if let Some(why) = self.unavailable() {
            return Box::pin(async move { Err(why) });
        }
        let dirs = self.prepare(account);
        let cfg = self.cfg.clone();
        let isolate = self.isolate;
        let uid = account.uid as u32;
        let label = account.id.clone();
        Box::pin(async move {
            let dirs = dirs.map_err(|e| format!("无法准备账号目录：{e}"))?;
            let (prog, args) = cfg
                .app_server
                .split_first()
                .ok_or_else(|| "[codex] app_server 为空".to_string())?;
            let mut cmd = Command::new(prog);
            cmd.args(args)
                .env_clear()
                .env("PATH", APP_SERVER_PATH)
                .env("HOME", &dirs.home)
                .env("CODEX_HOME", &dirs.codex_home)
                .env("TMPDIR", &dirs.tmp)
                .env("LANG", "C.UTF-8")
                .current_dir(&dirs.home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            for name in &cfg.pass_env {
                if let Ok(v) = std::env::var(name) {
                    cmd.env(name, v);
                }
            }
            if let Some(p) = &cfg.http_proxy {
                for v in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
                    cmd.env_remove(v).env_remove(v.to_ascii_lowercase());
                }
                if let Some(url) = p.url() {
                    cmd.env("HTTPS_PROXY", url)
                        .env("NO_PROXY", "localhost,127.0.0.1,::1");
                }
            }
            if isolate {
                // 标准库在以 root 设置 uid 时先清空附加组（setgroups），再 setgid、setuid。
                cmd.uid(uid).gid(uid);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("无法启动 app-server：{e}"))?;
            let stdin = child.stdin.take().expect("piped stdin");
            let stdout = child.stdout.take().expect("piped stdout");
            if let Some(err) = child.stderr.take() {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(err).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        tracing::debug!(account = %label, "app-server: {l}");
                    }
                });
            }
            Ok(AppServerIo {
                reader: Box::new(stdout),
                writer: Box::new(stdin),
                child: Some(child),
            })
        })
    }
}

/// 一个已初始化并核对过的 app-server 连接。
pub struct Conn {
    pub rpc: RpcClient,
    pub version: String,
    /// 进程内唯一的连接编号：判断执行环境是否注册在这条连接上（指针会被复用）。
    pub serial: u64,
    child: tokio::sync::Mutex<Option<Child>>,
}

impl Conn {
    /// 连接标记：本进程启动时生成的随机标识加连接编号。app-server 或 Runtime 重启后都会变，
    /// 用来判断请求派发后账号连接是否换过（13 实现记录的“结算”）。
    pub fn tag(&self) -> String {
        static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let boot = BOOT.get_or_init(|| crate::util::random_token(8));
        format!("{boot}:{}", self.serial)
    }

    /// 启动进程、初始化、核对版本与生效配置。失败时进程已结束。
    pub async fn open(
        spawner: &dyn Spawner,
        account: &CodexAccount,
        version: &str,
    ) -> Result<Self, String> {
        let io = spawner.spawn(account).await?;
        let conn = Self {
            rpc: RpcClient::spawn(io.reader, io.writer),
            version: String::new(),
            serial: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            child: tokio::sync::Mutex::new(io.child),
        };
        match conn.handshake(version).await {
            Ok(v) => Ok(Self { version: v, ..conn }),
            Err(e) => {
                conn.kill().await;
                Err(e)
            }
        }
    }

    async fn handshake(&self, version: &str) -> Result<String, String> {
        let init = self
            .rpc
            .request("initialize", proto::initialize_params(), RPC_TIMEOUT)
            .await
            .map_err(|e| format!("initialize 失败：{}", rpc_text(&e)))?;
        let ua = init["userAgent"].as_str().unwrap_or("");
        let got = proto::user_agent_version(ua)
            .ok_or_else(|| format!("无法从 userAgent 读出版本：{ua}"))?;
        if got != version {
            return Err(format!("app-server 版本 {got} 与要求的 {version} 不一致"));
        }
        self.rpc
            .notify("initialized", json!({}))
            .await
            .map_err(|e| format!("initialized 失败：{}", rpc_text(&e)))?;
        let read = self
            .rpc
            .request("config/read", json!({}), RPC_TIMEOUT)
            .await
            .map_err(|e| format!("config/read 失败：{}", rpc_text(&e)))?;
        let bad = proto::config_violations(&read);
        if !bad.is_empty() {
            return Err(format!("生效配置与生成的配置不符：{}", bad.join("、")));
        }
        Ok(got)
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rpc
            .request(method, params, RPC_TIMEOUT)
            .await
            .map_err(|e| format!("{method} 失败：{}", rpc_text(&e)))
    }

    /// 结束进程。
    pub async fn kill(&self) {
        if let Some(mut c) = self.child.lock().await.take() {
            let _ = c.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), c.wait()).await;
        }
    }

    /// 读取登录状态：`(状态, 身份)`。状态为 `ready` 或 `logged_out`。
    pub async fn read_account(&self) -> Result<(&'static str, Option<Value>), String> {
        let read = self
            .request("account/read", json!({"refreshToken": false}))
            .await?;
        match proto::identity(&read) {
            Some(id) => Ok(("ready", Some(id))),
            None => Ok(("logged_out", None)),
        }
    }
}

pub fn rpc_text(e: &RpcError) -> String {
    match e {
        RpcError::Remote { code, message } => format!("{message}（{code}）"),
        RpcError::Closed => "连接已关闭".into(),
        RpcError::Timeout => "超时".into(),
    }
}

/// 开始一次 ChatGPT 设备码登录的结果。只返回给发起的管理员，不落库。
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceCode {
    pub login_id: String,
    pub verification_url: String,
    pub user_code: String,
}

/// 设备码验证地址是否可信。
pub fn verification_url_ok(url: &str) -> bool {
    VERIFICATION_PREFIXES.iter().any(|p| url.starts_with(p))
        && !url.contains(['\n', '\r', ' ', '@'])
}

/// 开始设备码登录。地址不可信时取消登录。
pub async fn start_device_login(conn: &Conn) -> Result<DeviceCode, String> {
    let r = conn
        .request("account/login/start", json!({"type": "chatgptDeviceCode"}))
        .await?;
    let login_id = r["loginId"].as_str().unwrap_or("").to_string();
    let url = r["verificationUrl"].as_str().unwrap_or("").to_string();
    let code = r["userCode"].as_str().unwrap_or("").to_string();
    if login_id.is_empty() || code.is_empty() || !verification_url_ok(&url) {
        if !login_id.is_empty() {
            let _ = conn
                .request("account/login/cancel", json!({"loginId": login_id}))
                .await;
        }
        return Err("app-server 返回的验证地址不在允许的范围内，已取消登录".into());
    }
    Ok(DeviceCode {
        login_id,
        verification_url: url,
        user_code: code,
    })
}

/// 检查官方密钥的模型连接。读取密钥之前调用。
pub fn check_api_key_connection(conn: &ModelConnection) -> Result<(), String> {
    if !matches!(conn.kind, ProviderKind::Openai | ProviderKind::Responses) {
        return Err(format!(
            "模型连接 {} 不是 openai 或 responses 类型",
            conn.name
        ));
    }
    match conn.base_url.as_deref() {
        None => Ok(()),
        Some(u) if u.trim_end_matches('/') == OFFICIAL_BASE_URL => Ok(()),
        Some(_) => Err(format!(
            "模型连接 {} 设置了自定义地址，Codex 账号只接受官方 API 地址",
            conn.name
        )),
    }
}

/// 用官方密钥登录。先检查连接，再读取密钥。
pub async fn api_key_login(conn: &Conn, model: &ModelConnection) -> Result<(), String> {
    check_api_key_connection(model)?;
    let key = crate::runtime::provider::read_key(model).map_err(|e| e.to_string())?;
    conn.request(
        "account/login/start",
        json!({"type": "apiKey", "apiKey": key}),
    )
    .await
    .map(|_| ())
}

pub async fn logout(conn: &Conn) -> Result<(), String> {
    conn.request("account/logout", Value::Null)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_urls() {
        assert!(verification_url_ok("https://auth.openai.com/codex/device"));
        assert!(verification_url_ok("https://chatgpt.com/device"));
        assert!(!verification_url_ok(
            "https://evil.example/https://auth.openai.com/"
        ));
        assert!(!verification_url_ok("http://auth.openai.com/"));
        assert!(!verification_url_ok(
            "https://auth.openai.com.evil.example/"
        ));
        assert!(!verification_url_ok("https://chatgpt.com@evil.example/"));
    }

    fn model(kind: ProviderKind, base: Option<&str>) -> ModelConnection {
        ModelConnection {
            name: "m".into(),
            models: vec![],
            kind,
            base_url: base.map(str::to_string),
            api_key_env: Some("AGENT_OS_TEST_NEVER_SET".into()),
            api_key_file: None,
            http_proxy: None,
            context_tokens: 1,
            max_output_tokens: 1,
            bash_tool_models: vec![],
            bash_text_models: vec![],
            media: Default::default(),
            media_limits: Default::default(),
            max_request_attachments: None,
            max_request_attachment_bytes: None,
        }
    }

    #[test]
    fn api_key_connection_rules() {
        assert!(check_api_key_connection(&model(ProviderKind::Openai, None)).is_ok());
        assert!(
            check_api_key_connection(&model(
                ProviderKind::Openai,
                Some("https://api.openai.com/v1/")
            ))
            .is_ok()
        );
        assert!(
            check_api_key_connection(&model(
                ProviderKind::Openai,
                Some("https://proxy.example/v1")
            ))
            .is_err()
        );
        assert!(check_api_key_connection(&model(ProviderKind::Anthropic, None)).is_err());
    }

    #[test]
    fn code_mode_host_check() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("codex-0.178.0");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("codex"), "").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(real.join("codex"), bin.join("codex")).unwrap();
        let cfg = CodexConfig {
            app_server: vec![bin.join("codex").display().to_string(), "app-server".into()],
            ..Default::default()
        };
        // 默认取解开符号链接后的目录。
        let want = std::fs::canonicalize(&real)
            .unwrap()
            .join("codex-code-mode-host");
        assert_eq!(code_mode_host_path(&cfg), Some(want.clone()));
        let why = code_mode_host_problem(&cfg).expect("缺少时报告");
        assert!(why.contains(&want.display().to_string()), "{why}");
        // 不可执行仍报告；可执行后问题消失。
        std::fs::write(&want, "").unwrap();
        std::fs::set_permissions(&want, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(code_mode_host_problem(&cfg).is_some());
        std::fs::set_permissions(&want, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code_mode_host_problem(&cfg), None);
        // 目录不算。
        std::fs::remove_file(&want).unwrap();
        std::fs::create_dir(&want).unwrap();
        assert!(code_mode_host_problem(&cfg).is_some());
        // 包装脚本：写明路径；空字符串不检查。
        let wrapped = CodexConfig {
            app_server: vec!["/usr/local/sbin/codex-wrapper".into()],
            code_mode_host: Some(
                dir.path()
                    .join("x/codex-code-mode-host")
                    .display()
                    .to_string(),
            ),
            ..Default::default()
        };
        assert!(
            code_mode_host_problem(&wrapped)
                .unwrap()
                .contains("x/codex-code-mode-host")
        );
        let off = CodexConfig {
            code_mode_host: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(code_mode_host_path(&off), None);
        assert_eq!(code_mode_host_problem(&off), None);
    }

    #[test]
    fn prepare_writes_read_only_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cfg = CodexConfig {
            accounts_dir: dir.path().join("acc"),
            ..Default::default()
        };
        let sp = ProcessSpawner::without_isolation(cfg);
        let acct = CodexAccount {
            id: "a1".into(),
            uid: 64000,
            name: "A".into(),
            method: "chatgpt".into(),
            api_key_connection: None,
            status: "logged_out".into(),
            identity: None,
            diagnostic: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        // 两次准备都成功（第二次覆盖只读文件）。
        sp.prepare(&acct).unwrap();
        let d = sp.prepare(&acct).unwrap();
        let cfg_path = d.codex_home.join("config.toml");
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), CONFIG_TOML);
        let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444);
        let mode = std::fs::metadata(&d.root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // 生成的配置能解析，关键开关都关闭。
        let v: toml::Value = toml::from_str(CONFIG_TOML).unwrap();
        assert_eq!(v["features"]["memories"].as_bool(), Some(false));
        assert_eq!(v["skills"]["bundled"]["enabled"].as_bool(), Some(false));
        assert_eq!(v["approval_policy"].as_str(), Some("never"));
    }

    #[tokio::test]
    async fn app_server_gets_only_the_allowed_environment() {
        use tokio::io::AsyncReadExt;
        let dir = tempfile::tempdir().unwrap();
        let cfg = CodexConfig {
            app_server: vec!["/usr/bin/env".into()],
            accounts_dir: dir.path().join("acc"),
            pass_env: vec!["AGENT_OS_TEST_NEVER_SET".into()],
            http_proxy: Some(serde_json::from_value(json!("http://p.test:1")).unwrap()),
            ..Default::default()
        };
        let acct = CodexAccount {
            id: "a1".into(),
            uid: 64000,
            name: "A".into(),
            method: "chatgpt".into(),
            api_key_connection: None,
            status: "logged_out".into(),
            identity: None,
            diagnostic: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let mut io = ProcessSpawner::without_isolation(cfg)
            .spawn(&acct)
            .await
            .unwrap();
        let mut out = String::new();
        io.reader.read_to_string(&mut out).await.unwrap();
        let mut keys: Vec<&str> = out
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "CODEX_HOME",
                "HOME",
                "HTTPS_PROXY",
                "LANG",
                "NO_PROXY",
                "PATH",
                "TMPDIR"
            ]
        );
        assert!(out.contains("HTTPS_PROXY=http://p.test:1\n"));
        assert!(out.contains(&format!(
            "CODEX_HOME={}",
            dir.path().join("acc/a1/codex").display()
        )));
    }
}
