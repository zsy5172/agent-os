//! 配置文件。`[admin]` 见 16 与管理端后端实现，`[runtime]` 与
//! `[[model_connections]]` 见 `docs/implementation/runtime.md` 的“配置”，
//! `[database]` 见 `docs/implementation/storage.md`。

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use argon2::password_hash::phc::PasswordHash;
use ipnet::IpNet;
use serde::Deserialize;

use crate::proxy::HttpProxy;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/agent-os/agent-os.toml";
pub const DEFAULT_PORT: u16 = 7700;
/// 网页可以用的端口：默认是 1024 以上的全部。
pub const DEFAULT_PAGE_PORTS: &str = "1025-65535";

#[derive(Debug, Clone)]
pub struct Config {
    pub path: Option<PathBuf>,
    pub runtime: RuntimeConfig,
    pub model_connections: Vec<ModelConnection>,
    pub admin: AdminConfig,
    pub database: DatabaseConfig,
    pub messages: MessagesConfig,
    pub retention: RetentionConfig,
    pub manager: ManagerConfig,
    /// `[nodes]`：执行节点（18）。
    pub nodes: NodesConfig,
    /// `[codex]`：没有这一节时 Codex 后端不可用（13）。
    pub codex: Option<CodexConfig>,
    pub live: Option<LiveConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveConfig {
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    /// 语音模型的型号。
    #[serde(default = "default_live_model")]
    pub model: String,
    pub http_proxy: Option<HttpProxy>,
    pub voice: Option<String>,
    pub instructions: Option<String>,
    pub url: Option<String>,
}

fn default_live_model() -> String {
    "gpt-live-1.2".into()
}

/// `[codex]`：Codex 后端（13），见 docs/implementation/agent-backends.md 的“配置”。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    /// 宿主上启动 app-server 的命令。
    #[serde(default = "default_codex_app_server")]
    pub app_server: Vec<String>,
    /// 只读工具目录中的独立 codex-exec-server，或显式指定的旧版 CLI。
    #[serde(default = "default_codex_exec_server")]
    pub exec_server: String,
    /// 固定版本，app-server 与实例内的版本都必须等于它。
    #[serde(default = "default_codex_version")]
    pub version: String,
    #[serde(default = "default_codex_accounts_dir")]
    pub accounts_dir: PathBuf,
    #[serde(default = "default_codex_uid_base")]
    pub uid_base: u32,
    /// 额外传给 app-server 的环境变量名（代理、证书）。
    #[serde(default)]
    pub pass_env: Vec<String>,
    /// app-server 连接模型用的代理。不写时只看 `pass_env`。
    #[serde(default)]
    pub http_proxy: Option<HttpProxy>,
    /// 宿主上 `codex-code-mode-host` 的路径。不写时从 `app_server[0]` 推出，空字符串表示不检查。
    #[serde(default)]
    pub code_mode_host: Option<String>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            app_server: default_codex_app_server(),
            exec_server: default_codex_exec_server(),
            version: default_codex_version(),
            accounts_dir: default_codex_accounts_dir(),
            uid_base: default_codex_uid_base(),
            pass_env: Vec::new(),
            http_proxy: None,
            code_mode_host: None,
        }
    }
}

impl CodexConfig {
    fn validate(&self) -> Result<()> {
        if self.app_server.is_empty() || self.app_server[0].is_empty() {
            bail!("[codex] app_server 不能为空");
        }
        if !self.exec_server.starts_with('/') {
            bail!("[codex] exec_server 必须是实例内的绝对路径");
        }
        if self.version.trim().is_empty() {
            bail!("[codex] version 不能为空");
        }
        if !self.accounts_dir.is_absolute() {
            bail!("[codex] accounts_dir 必须是绝对路径");
        }
        if self.uid_base < 1000 {
            bail!("[codex] uid_base 不能小于 1000");
        }
        if let Some(p) = &self.http_proxy {
            p.check("[codex]")?;
        }
        if let Some(p) = &self.code_mode_host
            && !p.is_empty()
            && !p.starts_with('/')
        {
            bail!("[codex] code_mode_host 必须是绝对路径");
        }
        for n in &self.pass_env {
            if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                bail!("[codex] pass_env 含有无效的变量名：{n}");
            }
        }
        Ok(())
    }
}

fn default_codex_app_server() -> Vec<String> {
    vec!["/usr/local/bin/codex".into(), "app-server".into()]
}

fn default_codex_exec_server() -> String {
    "/opt/agent-os/bin/codex-exec-server".into()
}

fn default_codex_version() -> String {
    "0.178.0".into()
}

fn default_codex_accounts_dir() -> PathBuf {
    PathBuf::from("/var/lib/agent-os-codex")
}

fn default_codex_uid_base() -> u32 {
    64000
}

/// `[messages]`：实例间消息（17）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesConfig {
    /// 一对实例一小时内双向的 send、reply、ask 条数上限，0 表示不限。
    #[serde(default = "default_peer_per_hour")]
    pub peer_per_hour: u64,
}

impl Default for MessagesConfig {
    fn default() -> Self {
        Self {
            peer_per_hour: default_peer_per_hour(),
        }
    }
}

fn default_peer_per_hour() -> u64 {
    60
}

/// `[retention]`：记录的保留（04，docs/implementation/retention.md）。天数为 0 表示不按
/// 时间清理。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    pub job_output_days: u32,
    /// 每个实例的作业输出合计。
    #[serde(deserialize_with = "crate::media::size")]
    pub job_output_bytes: usize,
    pub history_days: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            job_output_days: 30,
            job_output_bytes: 256 << 20,
            history_days: 0,
        }
    }
}

impl RetentionConfig {
    fn validate(&self) -> Result<()> {
        if self.job_output_bytes < 16 << 20 {
            bail!("[retention] job_output_bytes 至少 16MiB");
        }
        if (1..7).contains(&self.history_days) {
            bail!("[retention] history_days 为 0 或至少 7");
        }
        Ok(())
    }
}

/// `[manager]`：管理 Agent（17）。节名为自定，见 docs/implementation/main-agent.md。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagerConfig {
    /// 未归档实例达到此数时，`agent admin create` 被拒绝。网页不受限。
    #[serde(default = "default_max_instances")]
    pub max_instances: u64,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            max_instances: default_max_instances(),
        }
    }
}

fn default_max_instances() -> u64 {
    20
}

/// `[nodes]`：执行节点（18）。节名为自定，见 docs/implementation/nodes.md 的“配置”。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodesConfig {
    /// 是否在本机运行实例（保留节点 `local`）。关闭后 Main 不需要 runc、虚拟机文件和 CNI。
    #[serde(default = "default_true")]
    pub local: bool,
    /// 节点子网的地址池，每个节点分到其中一个 /24（20，自定）。
    #[serde(default = "default_address_pool")]
    pub address_pool: IpNet,
}

impl Default for NodesConfig {
    fn default() -> Self {
        Self {
            local: true,
            address_pool: default_address_pool(),
        }
    }
}

pub fn default_address_pool() -> IpNet {
    "10.90.0.0/16".parse().expect("valid pool")
}

/// 地址池须为私网 IPv4，前缀在 /8 到 /23 之间。
pub fn check_address_pool(p: &IpNet) -> Result<()> {
    let IpNet::V4(v4) = p else {
        bail!("[nodes] address_pool 必须是 IPv4 网段");
    };
    if !(8..=23).contains(&v4.prefix_len()) {
        bail!("[nodes] address_pool 的前缀须在 /8 到 /23 之间");
    }
    let private: [ipnet::Ipv4Net; 3] = [
        "10.0.0.0/8".parse().unwrap(),
        "172.16.0.0/12".parse().unwrap(),
        "192.168.0.0/16".parse().unwrap(),
    ];
    if !private.iter().any(|n| n.contains(v4)) {
        bail!("[nodes] address_pool 必须是 RFC 1918 私网网段");
    }
    Ok(())
}

fn default_true() -> bool {
    true
}

/// `[database]`。不写时使用数据目录中的 SQLite。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_schema")]
    pub schema: String,
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    /// 服务器端语句超时；客户端最多再多等 5 秒。见 storage 的“超时与断线探测”。
    #[serde(default = "default_statement_timeout")]
    pub statement_timeout_secs: u64,
    /// 只为给出明确的错误：密码不能写在配置文件里。
    #[serde(default, skip_serializing)]
    password: Option<toml::Value>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: None,
            schema: default_schema(),
            password_env: None,
            password_file: None,
            ca_file: None,
            connect_timeout_secs: default_connect_timeout(),
            statement_timeout_secs: default_statement_timeout(),
            password: None,
        }
    }
}

fn default_schema() -> String {
    "public".into()
}
fn default_connect_timeout() -> u64 {
    10
}
fn default_statement_timeout() -> u64 {
    crate::db::DEFAULT_STATEMENT_TIMEOUT.as_secs()
}

enum DbUrl<'a> {
    Sqlite(&'a Path),
    Postgres(&'a str),
}

impl DatabaseConfig {
    fn kind(&self) -> Result<Option<DbUrl<'_>>> {
        let Some(url) = &self.url else {
            return Ok(None);
        };
        if let Some(p) = url.strip_prefix("sqlite:") {
            let p = Path::new(p);
            if !p.is_absolute() {
                bail!("[database] url 中的 SQLite 路径必须是绝对路径: {url}");
            }
            return Ok(Some(DbUrl::Sqlite(p)));
        }
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            return Ok(Some(DbUrl::Postgres(url)));
        }
        bail!("[database] url 只支持 sqlite:/绝对路径 或 postgres:// 地址")
    }

    fn validate(&self) -> Result<()> {
        if self.password.is_some() {
            bail!("[database] 不能直接写 password，请用 password_env 或 password_file");
        }
        let pg = match self.kind()? {
            Some(DbUrl::Postgres(url)) => {
                crate::db::PgSettings::check_url(url).context("[database] url")?;
                true
            }
            _ => false,
        };
        let pg_only = self.schema != default_schema()
            || self.password_env.is_some()
            || self.password_file.is_some()
            || self.ca_file.is_some()
            || self.connect_timeout_secs != default_connect_timeout()
            || self.statement_timeout_secs != default_statement_timeout();
        if !pg && pg_only {
            bail!(
                "[database] 的 schema、password_env、password_file、ca_file、connect_timeout_secs、statement_timeout_secs 只用于 PostgreSQL"
            );
        }
        if self.password_env.is_some() && self.password_file.is_some() {
            bail!("[database] password_env 与 password_file 只能写一个");
        }
        let s = self.schema.as_bytes();
        let schema_ok = !s.is_empty()
            && s.len() <= 63
            && (s[0].is_ascii_lowercase() || s[0] == b'_')
            && s.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_');
        if !schema_ok {
            bail!(
                "[database] schema 只能包含小写字母、数字和下划线，以小写字母或下划线开头，最长 63 个字符: {}",
                self.schema
            );
        }
        if !(1..=300).contains(&self.connect_timeout_secs) {
            bail!("[database] connect_timeout_secs 必须在 1 到 300 之间");
        }
        if !(1..=3600).contains(&self.statement_timeout_secs) {
            bail!("[database] statement_timeout_secs 必须在 1 到 3600 之间");
        }
        Ok(())
    }

    /// 解析出要打开的数据库。读取密码环境变量或密码文件。
    pub fn target(&self, data_dir: &Path) -> Result<crate::db::Target> {
        use crate::db::Target;
        let url = match self.kind()? {
            None => return Ok(Target::Sqlite(data_dir.join("agent-os.db"))),
            Some(DbUrl::Sqlite(p)) => return Ok(Target::Sqlite(p.to_path_buf())),
            Some(DbUrl::Postgres(url)) => url,
        };
        let password = if let Some(var) = &self.password_env {
            let v = std::env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .with_context(|| format!("[database] 密码环境变量 {var} 未设置"))?;
            Some(v)
        } else if let Some(path) = &self.password_file {
            check_secret_file(path);
            let v = std::fs::read_to_string(path)
                .with_context(|| format!("[database] 无法读取密码文件 {}", path.display()))?;
            let v = v.trim_end_matches(['\r', '\n']).to_string();
            if v.is_empty() {
                bail!("[database] 密码文件为空: {}", path.display());
            }
            Some(v)
        } else {
            None
        };
        let s = crate::db::PgSettings::new(
            url,
            &self.schema,
            password,
            self.ca_file.as_deref(),
            std::time::Duration::from_secs(self.connect_timeout_secs),
        )?
        .with_statement_timeout(std::time::Duration::from_secs(self.statement_timeout_secs));
        Ok(Target::Postgres(Box::new(s)))
    }
}

fn check_secret_file(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(m) = std::fs::metadata(path)
        && m.mode() & 0o077 != 0
    {
        tracing::warn!(path = %path.display(), mode = format!("{:o}", m.mode() & 0o777), "数据库密码文件权限宽于 0600");
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub driver: Driver,
    #[serde(default = "default_base_systems")]
    pub base_systems: Vec<String>,
    /// Main 等待实例内 agent.service 就绪的秒数。
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_secs: u64,
    /// 管理员停止实例时等待回执的秒数，超时后页面可以强制停止。
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_secs: u64,
    /// 仅 `driver = "sim"`：收到 console 消息后自动回复。
    #[serde(default)]
    pub sim_echo: bool,
    /// 容器用的 runc（25）。
    #[serde(default = "default_runc")]
    pub runc: PathBuf,
    /// 本机开放的运行方式（25）。不写时为本机支持的全部方式。
    #[serde(default)]
    pub isolation: Option<Vec<crate::store::Isolation>>,
    /// 工具目录：`bin/agent` 与 `bin/bash`，只读挂到实例的 `/opt/agent-os`。
    #[serde(default = "default_tools_dir")]
    pub tools_dir: PathBuf,
    /// 基础系统归档目录：`<名称>.tar.zst` 或 `<名称>.tar`。
    #[serde(default = "default_images_dir")]
    pub images_dir: PathBuf,
    /// 前台脚本的软超时，超过后转为后台作业。
    #[serde(default = "default_foreground_timeout")]
    pub foreground_timeout_secs: u64,
    /// 新来信到达时，脚本已运行满这段时间就转为后台作业。
    #[serde(default = "default_message_grace")]
    pub message_grace_secs: u64,
    #[serde(default)]
    pub network: NetworkConfig,
    /// 虚拟机用的程序和内核（25）。
    #[serde(default)]
    pub vm: VmConfig,
    /// 顶层的 `[hardware]`（24），解析配置时填入，不写在 `[runtime]` 里。
    #[serde(skip)]
    pub hardware: crate::hardware::HardwareConfig,
}

/// `[runtime.vm]`（25，isolation.md 的“虚拟机”）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    #[serde(default = "default_ch")]
    pub cloud_hypervisor: PathBuf,
    #[serde(default = "default_virtiofsd")]
    pub virtiofsd: PathBuf,
    #[serde(default = "default_kernel")]
    pub kernel: PathBuf,
    #[serde(default = "default_initrd")]
    pub initrd: PathBuf,
    #[serde(default = "default_modules")]
    pub modules: PathBuf,
    #[serde(default = "default_disk_gib")]
    pub disk_gib: u64,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            cloud_hypervisor: default_ch(),
            virtiofsd: default_virtiofsd(),
            kernel: default_kernel(),
            initrd: default_initrd(),
            modules: default_modules(),
            disk_gib: default_disk_gib(),
        }
    }
}

const VM_DIR: &str = "/usr/lib/agent-os/vm";
fn default_ch() -> PathBuf {
    Path::new(VM_DIR).join("cloud-hypervisor")
}
fn default_virtiofsd() -> PathBuf {
    Path::new(VM_DIR).join("virtiofsd")
}
fn default_kernel() -> PathBuf {
    Path::new(VM_DIR).join(if cfg!(target_arch = "aarch64") {
        "Image"
    } else {
        "vmlinux"
    })
}
fn default_initrd() -> PathBuf {
    Path::new(VM_DIR).join("initrd.img")
}
fn default_modules() -> PathBuf {
    Path::new(VM_DIR).join("modules")
}
fn default_disk_gib() -> u64 {
    16
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default = "default_bridge")]
    pub bridge: String,
    /// 本机节点的实例网段。不写时由 Main 记录或从地址池分配（20）。
    #[serde(default)]
    pub subnet: Option<IpNet>,
    #[serde(default = "default_cni_bin_dir")]
    pub cni_bin_dir: PathBuf,
    /// 跨节点 TCP 的截获端口，监听在网桥地址上（20，自定）。
    #[serde(default = "default_relay_port")]
    pub relay_port: u16,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bridge: default_bridge(),
            subnet: None,
            cni_bin_dir: default_cni_bin_dir(),
            relay_port: default_relay_port(),
        }
    }
}

fn default_runc() -> PathBuf {
    PathBuf::from("/usr/bin/runc")
}
fn default_tools_dir() -> PathBuf {
    PathBuf::from("/opt/agent-os")
}
fn default_images_dir() -> PathBuf {
    PathBuf::from("/var/lib/agent-os/images")
}
fn default_foreground_timeout() -> u64 {
    120
}
fn default_message_grace() -> u64 {
    10
}
fn default_relay_port() -> u16 {
    7790
}

fn default_bridge() -> String {
    "aos0".into()
}
/// 第 4 批之前程序里的默认网段：升级安装的本机节点沿用它（20）。
pub const LEGACY_SUBNET: &str = "10.88.0.0/16";
fn default_cni_bin_dir() -> PathBuf {
    PathBuf::from("/usr/lib/cni")
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            driver: Driver::default(),
            base_systems: default_base_systems(),
            ready_timeout_secs: default_ready_timeout(),
            stop_timeout_secs: default_stop_timeout(),
            sim_echo: false,
            runc: default_runc(),
            isolation: None,
            tools_dir: default_tools_dir(),
            images_dir: default_images_dir(),
            foreground_timeout_secs: default_foreground_timeout(),
            message_grace_secs: default_message_grace(),
            network: NetworkConfig::default(),
            vm: VmConfig::default(),
            hardware: Default::default(),
        }
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("/var/lib/agent-os")
}
fn default_base_systems() -> Vec<String> {
    vec!["debian-13".into()]
}
fn default_ready_timeout() -> u64 {
    30
}
fn default_stop_timeout() -> u64 {
    30
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    /// 运行真实实例（虚拟机或容器）。
    #[default]
    Real,
    Sim,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConnection {
    pub name: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// 接口类型：`openai`、`responses` 或 `anthropic`。
    #[serde(default)]
    pub kind: ProviderKind,
    #[serde(default, skip_serializing)]
    pub base_url: Option<String>,
    /// 密钥来源。密钥本身不写入配置，也不出现在接口响应里。
    #[serde(default, skip_serializing)]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing)]
    pub api_key_file: Option<PathBuf>,
    /// 连接这个模型用的代理：不写时按环境变量，空字符串表示直连。
    #[serde(default, skip_serializing)]
    pub http_proxy: Option<HttpProxy>,
    #[serde(default = "default_context_tokens")]
    pub context_tokens: u64,
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u64,
    /// 用单一 `bash` 工具传送脚本的模型（01），必须同时列在 `models` 里。
    /// `openai` 和 `responses` 默认采用此方式。
    #[serde(default)]
    pub bash_tool_models: Vec<String>,
    /// 把脚本写在回答正文里的模型，必须同时列在 `models` 里。
    /// `anthropic` 默认采用此方式，旧版 Chat Completions 可以显式选用。
    #[serde(default)]
    pub bash_text_models: Vec<String>,
    /// 每个型号接受的附件类型（23）。没有列出的不接受。
    #[serde(default)]
    pub media: std::collections::BTreeMap<String, Vec<crate::media::Kind>>,
    /// 各类型的上限和估算 token 的数值。
    #[serde(default)]
    pub media_limits: crate::media::Limits,
    /// 每次请求最多附带几个附件，只能调低。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_attachments: Option<usize>,
    /// 带附件的请求整个 JSON 的字节数上限，只能调低。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::media::optional_size"
    )]
    pub max_request_attachment_bytes: Option<usize>,
}

impl ModelConnection {
    /// 型号是否接受这种附件。
    pub fn accepts_media(&self, model: &str, kind: crate::media::Kind) -> bool {
        self.media.get(model).is_some_and(|k| k.contains(&kind))
    }

    /// 型号接受的附件类型和上限。
    pub fn accepted_media(&self, model: &str) -> crate::media::Accepts {
        let kinds = self.media.get(model).into_iter().flatten();
        kinds
            .map(|k| (k.name().to_string(), self.media_limits.accept(*k)))
            .collect()
    }

    /// 带附件的请求最多多少字节。
    pub fn attachment_budget(&self) -> usize {
        self.max_request_attachment_bytes
            .unwrap_or(crate::media::REQUEST_MAX)
    }

    /// 该模型是否用单一 `bash` 工具传送脚本。
    pub fn bash_tool(&self, model: &str) -> bool {
        let listed = |l: &[String]| l.iter().any(|m| m == model);
        match self.kind {
            ProviderKind::Openai | ProviderKind::Responses => !listed(&self.bash_text_models),
            ProviderKind::Anthropic => listed(&self.bash_tool_models),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Openai,
    Anthropic,
    /// OpenAI Responses 接口，支持消息阶段（01）。
    Responses,
}

impl ProviderKind {
    pub fn name(self) -> &'static str {
        match self {
            ProviderKind::Openai => "openai",
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Responses => "responses",
        }
    }

    /// 接口的请求格式能不能携带这种附件（23）。
    pub fn carries(self, kind: crate::media::Kind) -> bool {
        self != ProviderKind::Anthropic || kind != crate::media::Kind::Audio
    }
}

fn default_context_tokens() -> u64 {
    128_000
}
fn default_max_output() -> u64 {
    8192
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsMode {
    SelfSigned,
    Files { cert: PathBuf, key: PathBuf },
    Off,
}

/// 浏览器访问用的来源，规范化后的形式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicOrigin {
    pub scheme: String,
    /// 不含方括号的主机名或 IP，小写。
    pub host: String,
    pub port: u16,
}

impl PublicOrigin {
    pub fn parse(s: &str) -> Result<Self> {
        let (scheme, rest) = s
            .split_once("://")
            .with_context(|| format!("来源缺少协议: {s}"))?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            bail!("来源只支持 http 或 https: {s}");
        }
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
            bail!("来源不能包含路径、查询或用户信息: {s}");
        }
        let (host, port) = split_authority(rest, default_port(&scheme))
            .with_context(|| format!("来源的主机或端口无效: {s}"))?;
        Ok(Self { scheme, host, port })
    }

    /// `scheme://host[:port]`，默认端口省略，IPv6 加方括号。
    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority())
    }

    pub fn authority(&self) -> String {
        format_authority(&self.host, self.port, default_port(&self.scheme))
    }
}

pub fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

pub fn format_authority(host: &str, port: u16, default: u16) -> String {
    let h = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if port == default {
        h
    } else {
        format!("{h}:{port}")
    }
}

/// 拆分 `host[:port]`，返回小写主机（IPv6 去掉方括号）和端口。
pub fn split_authority(s: &str, default: u16) -> Option<(String, u16)> {
    if s.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        h.parse::<std::net::Ipv6Addr>().ok()?;
        let port = match after {
            "" => default,
            p => p.strip_prefix(':')?.parse().ok()?,
        };
        (h.to_string(), port)
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) => {
                if h.contains(':') {
                    return None;
                }
                (h.to_string(), p.parse().ok()?)
            }
            None => (s.to_string(), default),
        }
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'))
    {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

#[derive(Debug, Clone)]
pub struct Credentials {
    pub username: String,
    pub password_hash: String,
    /// 密码哈希的指纹。会话记录与当前值不同即失效。
    pub fingerprint: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushConfig {
    pub enabled: bool,
    pub subject: Option<String>,
    pub detail: Option<String>,
    pub allow_endpoint_hosts: Vec<String>,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            subject: None,
            detail: None,
            allow_endpoint_hosts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdminConfig {
    pub push: PushConfig,
    pub listen: Vec<SocketAddr>,
    pub public_origin: Vec<PublicOrigin>,
    pub tls: TlsMode,
    pub credentials: Option<Credentials>,
    /// 未配置或无法使用管理员账号的原因，显示在未配置页面和日志里。
    pub credentials_problem: Option<String>,
    pub session_idle_minutes: u64,
    pub session_max_hours: u64,
    pub trusted_proxies: Vec<IpNet>,
    /// 实例用 `agent port open` 能申请的端口。`None` 表示关闭。
    pub page_ports: Option<std::ops::RangeInclusive<u16>>,
    /// 管理端不能启动的原因。为 `Some` 时不监听，实例照常运行。
    pub startup_problem: Option<String>,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self::from_raw(RawAdmin::default())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdmin {
    #[serde(default)]
    push: PushConfig,
    #[serde(default)]
    listen: Option<OneOrMany>,
    #[serde(default)]
    public_origin: Option<OneOrMany>,
    #[serde(default)]
    tls: Option<String>,
    #[serde(default)]
    tls_cert: Option<PathBuf>,
    #[serde(default)]
    tls_key: Option<PathBuf>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password_hash: Option<String>,
    #[serde(default)]
    session_idle_minutes: Option<u64>,
    #[serde(default)]
    session_max_hours: Option<u64>,
    #[serde(default)]
    trusted_proxies: Vec<String>,
    #[serde(default)]
    page_ports: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

impl AdminConfig {
    fn from_raw(raw: RawAdmin) -> Self {
        let mut problems: Vec<String> = Vec::new();

        let listen_raw = raw.listen.map(OneOrMany::into_vec).unwrap_or_else(|| {
            vec![
                format!("0.0.0.0:{DEFAULT_PORT}"),
                format!("[::]:{DEFAULT_PORT}"),
            ]
        });
        let mut listen = Vec::new();
        for l in listen_raw {
            match l.parse::<SocketAddr>() {
                Ok(a) => listen.push(a),
                Err(_) => problems.push(format!("listen 地址无效: {l}")),
            }
        }
        if listen.is_empty() && problems.is_empty() {
            problems.push("listen 为空".into());
        }

        let mut public_origin = Vec::new();
        for o in raw
            .public_origin
            .map(OneOrMany::into_vec)
            .unwrap_or_default()
        {
            match PublicOrigin::parse(&o) {
                Ok(p) => public_origin.push(p),
                Err(e) => problems.push(e.to_string()),
            }
        }

        let mut trusted_proxies = Vec::new();
        for p in raw.trusted_proxies {
            let parsed = p
                .parse::<IpNet>()
                .or_else(|_| p.parse::<IpAddr>().map(IpNet::from));
            match parsed {
                Ok(n) => trusted_proxies.push(n),
                Err(_) => problems.push(format!("trusted_proxies 条目无效: {p}")),
            }
        }

        let page_ports = match raw.page_ports.as_deref().unwrap_or(DEFAULT_PAGE_PORTS) {
            "off" => None,
            r => {
                let parsed = parse_ports(r);
                if parsed.is_none() {
                    problems.push(format!("page_ports 须写成 \"1025-65535\" 或 \"off\": {r}"));
                }
                parsed
            }
        };

        let tls = match raw.tls.as_deref().unwrap_or("self-signed") {
            "self-signed" => TlsMode::SelfSigned,
            "off" => TlsMode::Off,
            "files" => match (raw.tls_cert, raw.tls_key) {
                (Some(cert), Some(key)) => TlsMode::Files { cert, key },
                _ => {
                    problems.push("tls = \"files\" 需要 tls_cert 和 tls_key".into());
                    TlsMode::Off
                }
            },
            other => {
                problems.push(format!("tls 只能是 self-signed、files 或 off: {other}"));
                TlsMode::Off
            }
        };

        if tls == TlsMode::Off
            && problems.is_empty()
            && trusted_proxies.is_empty()
            && !listen.iter().all(|a| a.ip().is_loopback())
        {
            problems.push(
                "tls = \"off\" 时 listen 必须全部是回环地址，或者设置 trusted_proxies".into(),
            );
        }

        let (credentials, credentials_problem) = match (raw.username, raw.password_hash) {
            (Some(u), Some(h)) if !u.is_empty() => match PasswordHash::new(&h) {
                Ok(parsed) if parsed.algorithm.as_str() == "argon2id" => (
                    Some(Credentials {
                        fingerprint: crate::util::sha256_hex(h.as_bytes()),
                        username: u,
                        password_hash: h,
                    }),
                    None,
                ),
                Ok(_) => (None, Some("password_hash 不是 Argon2id 哈希".into())),
                Err(_) => (None, Some("password_hash 无法解析".into())),
            },
            _ => (None, Some("未配置 username 或 password_hash".into())),
        };

        Self {
            push: raw.push,
            listen,
            public_origin,
            tls,
            credentials,
            credentials_problem,
            session_idle_minutes: raw.session_idle_minutes.unwrap_or(720),
            session_max_hours: raw.session_max_hours.unwrap_or(168),
            trusted_proxies,
            page_ports,
            startup_problem: if problems.is_empty() {
                None
            } else {
                Some(problems.join("；"))
            },
        }
    }

    pub fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        let ip = canonical_ip(ip);
        self.trusted_proxies.iter().any(|n| n.contains(&ip))
    }
}

/// `低-高`，两端都算在内，不含 0。
fn parse_ports(s: &str) -> Option<std::ops::RangeInclusive<u16>> {
    let (a, b) = s.split_once('-')?;
    let (a, b): (u16, u16) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (a > 0 && a <= b).then_some(a..=b)
}

/// IPv4 映射的 IPv6 地址按 IPv4 处理。
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    runtime: RuntimeConfig,
    #[serde(default)]
    model_connections: Vec<ModelConnection>,
    #[serde(default)]
    admin: Option<toml::Value>,
    #[serde(default)]
    database: DatabaseConfig,
    #[serde(default)]
    messages: MessagesConfig,
    #[serde(default)]
    retention: RetentionConfig,
    #[serde(default)]
    manager: ManagerConfig,
    #[serde(default)]
    nodes: NodesConfig,
    #[serde(default)]
    codex: Option<CodexConfig>,
    live: Option<LiveConfig>,
    #[serde(default)]
    hardware: crate::hardware::HardwareConfig,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("无法读取配置文件 {}", path.display()))?;
        check_permissions(path);
        let mut cfg = Self::parse(&text)?;
        cfg.path = Some(path.to_path_buf());
        Ok(cfg)
    }

    /// 解析配置文本。`[admin]` 的错误不会使整个配置失败：管理端改为
    /// 未配置或不启动，实例照常运行。
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawFile = toml::from_str(text).context("配置文件格式错误")?;
        let admin = match raw.admin {
            None => AdminConfig::default(),
            Some(v) => match v.try_into::<RawAdmin>() {
                Ok(r) => AdminConfig::from_raw(r),
                Err(e) => AdminConfig {
                    startup_problem: Some(format!("[admin] 无法解析: {e}")),
                    credentials: None,
                    credentials_problem: Some("[admin] 无法解析".into()),
                    ..AdminConfig::default()
                },
            },
        };
        raw.database.validate()?;
        if let Some(live) = &raw.live
            && live.api_key_file.is_some()
            && live.api_key_env.is_some()
        {
            bail!("[live] 只能指定 api_key_env 和 api_key_file 其中之一");
        }
        if let Some(live) = &raw.live {
            if live.model.trim().is_empty() {
                bail!("[live] model 不能为空");
            }
            if let Some(p) = &live.http_proxy {
                p.check("[live]")?;
            }
        }
        if raw.runtime.ready_timeout_secs == 0 {
            bail!("[runtime] ready_timeout_secs 必须大于零");
        }
        raw.retention.validate()?;
        if let Some(c) = &raw.codex {
            c.validate()?;
        }
        let mut names = std::collections::HashSet::new();
        for c in &raw.model_connections {
            if !names.insert(c.name.clone()) {
                bail!("模型连接重名: {}", c.name);
            }
            if let Some(p) = &c.http_proxy {
                p.check(&format!("模型连接 {}", c.name))?;
            }
            if c.max_request_attachment_bytes
                .is_some_and(|n| n == 0 || n > crate::media::REQUEST_MAX)
            {
                bail!(
                    "模型连接 {} 的 max_request_attachment_bytes 须为 1 到 20MiB",
                    c.name
                );
            }
            if c.max_request_attachments
                .is_some_and(|n| n == 0 || n > crate::media::REQUEST_COUNT)
            {
                bail!(
                    "模型连接 {} 的 max_request_attachments 须为 1 到 50",
                    c.name
                );
            }
            if let Err(e) = c.media_limits.validate() {
                bail!("模型连接 {}：{e}", c.name);
            }
            for (model, kinds) in &c.media {
                if !c.models.contains(model) {
                    bail!("模型连接 {} 的 media 里的 {model} 不在 models 里", c.name);
                }
                if let Some(k) = kinds.iter().find(|k| !c.kind.carries(**k)) {
                    bail!(
                        "模型连接 {} 的 {model} 声明了 {}，{} 接口不能携带",
                        c.name,
                        k.name(),
                        c.kind.name()
                    );
                }
            }
            for (key, list) in [
                ("bash_tool_models", &c.bash_tool_models),
                ("bash_text_models", &c.bash_text_models),
            ] {
                if let Some(m) = list.iter().find(|m| !c.models.contains(m)) {
                    bail!("模型连接 {} 的 {key} 里的 {m} 不在 models 里", c.name);
                }
            }
            if let Some(m) = c
                .bash_tool_models
                .iter()
                .find(|m| c.bash_text_models.contains(m))
            {
                bail!(
                    "模型连接 {} 的 {m} 不能同时列在 bash_tool_models 和 bash_text_models 里",
                    c.name
                );
            }
        }
        let mut runtime = raw.runtime;
        runtime.hardware = raw.hardware;
        Ok(Self {
            path: None,
            runtime,
            model_connections: raw.model_connections,
            admin,
            database: raw.database,
            messages: raw.messages,
            retention: raw.retention,
            manager: raw.manager,
            nodes: {
                check_address_pool(&raw.nodes.address_pool)?;
                raw.nodes
            },
            codex: raw.codex,
            live: raw.live,
        })
    }
}

fn check_permissions(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(m) = std::fs::metadata(path) {
        if m.uid() != 0 {
            tracing::warn!(path = %path.display(), "配置文件不属于 root");
        }
        if m.mode() & 0o137 != 0 {
            tracing::warn!(path = %path.display(), mode = format!("{:o}", m.mode() & 0o777), "配置文件权限宽于 0640");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_section_is_optional_with_defaults() {
        assert!(Config::parse("").unwrap().codex.is_none());
        let c = Config::parse("[codex]\n").unwrap().codex.unwrap();
        assert_eq!(c, CodexConfig::default());
        assert_eq!(c.version, "0.178.0");
        let c = Config::parse(
            "[codex]\napp_server = [\"/opt/codex\", \"app-server\"]\npass_env = [\"HTTPS_PROXY\"]\n",
        )
        .unwrap()
        .codex
        .unwrap();
        assert_eq!(c.app_server[0], "/opt/codex");
        assert!(Config::parse("[codex]\nexec_server = \"codex\"\n").is_err());
        assert!(Config::parse("[codex]\npass_env = [\"A=B\"]\n").is_err());
        assert!(Config::parse("[codex]\nbogus = 1\n").is_err());
        assert!(Config::parse("[codex]\ncode_mode_host = \"bin/x\"\n").is_err());
        let c = Config::parse("[codex]\ncode_mode_host = \"\"\n")
            .unwrap()
            .codex
            .unwrap();
        assert_eq!(c.code_mode_host.as_deref(), Some(""));
    }

    #[test]
    fn live_model_and_proxies() {
        let c = Config::parse("[live]\n").unwrap().live.unwrap();
        assert_eq!(c.model, "gpt-live-1.2");
        assert!(c.http_proxy.is_none());
        let c = Config::parse(
            "[live]\nmodel = \"m\"\nhttp_proxy = \"http://p.test:1\"\n
             [codex]\nhttp_proxy = \"\"\n
             [[model_connections]]\nname = \"a\"\nhttp_proxy = \"http://u:p@p.test:2\"\n",
        )
        .unwrap();
        assert_eq!(c.live.as_ref().unwrap().model, "m");
        assert_eq!(
            c.live.unwrap().http_proxy.unwrap().url(),
            Some("http://p.test:1")
        );
        assert_eq!(c.codex.unwrap().http_proxy.unwrap().url(), None);
        // 接口里的模型连接不带代理。
        let shown = serde_json::to_string(&c.model_connections).unwrap();
        assert!(!shown.contains("p.test"), "{shown}");
        for (bad, at) in [
            ("[live]\nmodel = \"\"\n", "[live]"),
            ("[live]\nhttp_proxy = \"p:hunter2\"\n", "[live]"),
            ("[codex]\nhttp_proxy = \"p:hunter2\"\n", "[codex]"),
            (
                "[[model_connections]]\nname = \"a\"\nhttp_proxy = \"p:hunter2\"\n",
                "模型连接 a",
            ),
        ] {
            let e = format!("{:#}", Config::parse(bad).unwrap_err());
            assert!(e.contains(at) && !e.contains("hunter2"), "{e}");
        }
    }

    #[test]
    fn defaults_listen_everywhere_with_tls() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.admin.listen.len(), 2);
        assert_eq!(c.admin.tls, TlsMode::SelfSigned);
        assert!(c.admin.credentials.is_none());
        assert!(c.admin.startup_problem.is_none());
    }

    #[test]
    fn push_is_enabled_by_default_and_can_be_disabled() {
        for text in [
            "",
            "[admin]",
            "[admin.push]",
            "[admin.push]\ndetail = \"none\"",
        ] {
            assert!(Config::parse(text).unwrap().admin.push.enabled, "{text}");
        }
        assert!(
            !Config::parse("[admin.push]\nenabled = false")
                .unwrap()
                .admin
                .push
                .enabled
        );
    }

    #[test]
    fn plain_http_needs_loopback_or_proxy() {
        let c = Config::parse("[admin]\ntls = \"off\"\n").unwrap();
        assert!(c.admin.startup_problem.is_some());
        let c = Config::parse("[admin]\ntls = \"off\"\nlisten = \"127.0.0.1:7700\"\n").unwrap();
        assert!(c.admin.startup_problem.is_none());
        let c =
            Config::parse("[admin]\ntls = \"off\"\ntrusted_proxies = [\"10.0.0.1/32\"]\n").unwrap();
        assert!(c.admin.startup_problem.is_none());
    }

    #[test]
    fn bad_hash_means_not_configured() {
        let c = Config::parse("[admin]\nusername = \"admin\"\npassword_hash = \"x\"\n").unwrap();
        assert!(c.admin.credentials.is_none());
        assert!(c.admin.credentials_problem.is_some());
    }

    #[test]
    fn plaintext_password_field_rejected() {
        let c = Config::parse("[admin]\nusername = \"admin\"\npassword = \"secret\"\n").unwrap();
        assert!(c.admin.credentials.is_none());
        assert!(c.admin.startup_problem.is_some());
    }

    #[test]
    fn database_defaults_to_sqlite_in_data_dir() {
        let c = Config::parse("").unwrap();
        let t = c.database.target(Path::new("/var/lib/agent-os")).unwrap();
        assert!(
            matches!(t, crate::db::Target::Sqlite(p) if p == Path::new("/var/lib/agent-os/agent-os.db"))
        );
        let c = Config::parse("[database]\nurl = \"sqlite:/srv/a.db\"\n").unwrap();
        let t = c.database.target(Path::new("/x")).unwrap();
        assert!(matches!(t, crate::db::Target::Sqlite(p) if p == Path::new("/srv/a.db")));
        assert!(Config::parse("[database]\nurl = \"sqlite:a.db\"\n").is_err());
        assert!(Config::parse("[database]\nurl = \"mysql://h/db\"\n").is_err());
    }

    #[test]
    fn database_password_never_in_config() {
        let base = "[database]\nurl = \"postgres://agent_os@db.example.test/agent_os\"\n";
        assert!(Config::parse(base).is_ok());
        let c = Config::parse(&format!("{base}password = \"x\"\n"));
        assert!(c.unwrap_err().to_string().contains("password_env"));
        let c = Config::parse(
            "[database]\nurl = \"postgres://agent_os:secret@db.example.test/agent_os\"\n",
        );
        assert!(format!("{:#}", c.unwrap_err()).contains("密码"));
        assert!(
            Config::parse(
                "[database]\nurl = \"postgres://agent_os@db.example.test/agent_os?password=x\"\n"
            )
            .is_err()
        );
        assert!(
            Config::parse(&format!(
                "{base}password_env = \"A\"\npassword_file = \"/etc/agent-os/db\"\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn database_options_checked() {
        let base = "[database]\nurl = \"postgres://agent_os@db.example.test/agent_os\"\n";
        assert!(Config::parse(&format!("{base}schema = \"agent_os_2\"\n")).is_ok());
        for bad in ["Agent", "1x", "a-b", "a;b", ""] {
            assert!(
                Config::parse(&format!("{base}schema = \"{bad}\"\n")).is_err(),
                "{bad}"
            );
        }
        for mode in ["prefer", "allow", "verify-ca"] {
            assert!(
                Config::parse(&format!(
                    "[database]\nurl = \"postgres://u@h/d?sslmode={mode}\"\n"
                ))
                .is_err()
            );
        }
        assert!(
            Config::parse("[database]\nurl = \"postgres://u@h/d?options=-c%20x%3Dy\"\n").is_err()
        );
        assert!(Config::parse("[database]\nschema = \"other\"\n").is_err());
        assert!(Config::parse(&format!("{base}connect_timeout_secs = 0\n")).is_err());
        assert!(Config::parse(&format!("{base}statement_timeout_secs = 5\n")).is_ok());
        for bad in [0, 3601] {
            assert!(Config::parse(&format!("{base}statement_timeout_secs = {bad}\n")).is_err());
        }
        // 只用于 PostgreSQL。
        assert!(Config::parse("[database]\nstatement_timeout_secs = 5\n").is_err());
    }

    #[test]
    fn retention_defaults_and_bounds() {
        let parse = |body: &str| Config::parse(&format!("[runtime]\ndata_dir='/tmp/x'\n{body}"));
        assert_eq!(parse("").unwrap().retention, RetentionConfig::default());
        let c = parse("[retention]\njob_output_bytes = \"64MiB\"\nhistory_days = 90\n").unwrap();
        assert_eq!(c.retention.job_output_bytes, 64 << 20);
        assert_eq!(
            (c.retention.job_output_days, c.retention.history_days),
            (30, 90)
        );
        for bad in [
            "job_output_bytes = \"8MiB\"",
            "history_days = 3",
            "days = 1",
        ] {
            assert!(parse(&format!("[retention]\n{bad}\n")).is_err(), "{bad}");
        }
    }

    #[test]
    fn media_kinds_and_limits() {
        let conn = |kind: &str, rest: &str| {
            Config::parse(&format!(
                "[[model_connections]]\nname = \"r\"\nkind = \"{kind}\"\nmodels = [\"a\", \"b\"]\n{rest}"
            ))
            .map(|c| c.model_connections[0].clone())
        };
        let c = conn(
            "openai",
            "media = { a = [\"image\", \"audio\"], b = [\"pdf\"] }\nmax_request_attachments = 5\n\
             max_request_attachment_bytes = \"8MiB\"\n[model_connections.media_limits.audio]\n\
             max_seconds = 30\ntokens_per_second = 40\n[model_connections.media_limits.pdf]\nmax_bytes = \"512KiB\"\n",
        )
        .unwrap();
        assert_eq!(c.attachment_budget(), 8 << 20);
        assert_eq!(c.max_request_attachments, Some(5));
        let a = c.accepted_media("a");
        assert_eq!(a.keys().collect::<Vec<_>>(), ["audio", "image"]);
        assert_eq!(a["audio"].max_seconds, Some(30));
        assert_eq!(c.accepted_media("b")["pdf"].max_bytes, 512 << 10);
        assert!(c.accepted_media("c").is_empty());
        assert_eq!(c.media_limits.tokens(crate::media::Kind::Audio, 0, 2), 80);

        assert!(conn("responses", "media = { a = [\"audio\", \"pdf\"] }\n").is_ok());
        assert!(conn("anthropic", "media = { a = [\"image\", \"pdf\"] }\n").is_ok());
        for (kind, bad, want) in [
            (
                "anthropic",
                "media = { a = [\"audio\"] }\n",
                "anthropic 接口不能携带",
            ),
            ("openai", "media = { a = [\"video\"] }\n", "video"),
            ("openai", "media = { c = [\"image\"] }\n", "不在 models 里"),
            ("openai", "max_request_attachments = 51\n", "1 到 50"),
            (
                "openai",
                "max_request_attachment_bytes = \"21MiB\"\n",
                "20MiB",
            ),
            ("openai", "max_request_attachment_bytes = \"8MB\"\n", "8MB"),
            (
                "openai",
                "[model_connections.media_limits.audio]\nmax_seconds = 121\n",
                "audio.max_seconds",
            ),
            (
                "openai",
                "[model_connections.media_limits.image]\ntokens = 0\n",
                "必须大于 0",
            ),
        ] {
            let e = format!("{:#}", conn(kind, bad).unwrap_err());
            assert!(e.contains(want), "{bad}：{e}");
        }
    }

    #[test]
    fn bash_tool_models_must_be_listed() {
        let conn = |kind: &str, rest: &str| {
            Config::parse(&format!(
                "[[model_connections]]\nname = \"r\"\nkind = \"{kind}\"\nmodels = [\"a\", \"b\"]\n{rest}"
            ))
            .map(|c| c.model_connections[0].clone())
        };
        // 未指定 kind 的连接使用 Chat Completions，models 留空时也默认提供工具。
        let defaults = Config::parse("[[model_connections]]\nname = \"default\"\n").unwrap();
        assert!(defaults.model_connections[0].bash_tool("any-model"));
        for (kind, tool) in [("openai", true), ("anthropic", false), ("responses", true)] {
            assert_eq!(conn(kind, "").unwrap().bash_tool("a"), tool, "{kind}");
            let c = conn(
                kind,
                "bash_tool_models = [\"a\"]\nbash_text_models = [\"b\"]\n",
            );
            let c = c.unwrap();
            assert!(c.bash_tool("a") && !c.bash_tool("b"), "{kind}");
            for (key, bad) in [
                ("bash_tool_models", "bash_tool_models = [\"c\"]\n"),
                ("bash_text_models", "bash_text_models = [\"c\"]\n"),
                (
                    "不能同时",
                    "bash_text_models = [\"b\"]\nbash_tool_models = [\"b\"]\n",
                ),
            ] {
                let e = conn(kind, bad).unwrap_err();
                assert!(format!("{e:#}").contains(key), "{e:#}");
            }
        }
    }

    #[test]
    fn origins_normalize() {
        let o = PublicOrigin::parse("HTTPS://Admin.Example.test:443/").unwrap();
        assert_eq!(o.origin(), "https://admin.example.test");
        let o = PublicOrigin::parse("https://[::1]:7700").unwrap();
        assert_eq!(o.origin(), "https://[::1]:7700");
        assert!(PublicOrigin::parse("https://a/b").is_err());
    }
}
