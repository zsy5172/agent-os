//! 配置文件。`[admin]` 见 16 与管理端后端实现，`[runtime]` 与
//! `[[model_connections]]` 见 `docs/implementation/runtime.md` 的“配置”。

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use argon2::password_hash::phc::PasswordHash;
use ipnet::IpNet;
use serde::Deserialize;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/agent-os/agent-os.toml";
pub const DEFAULT_PORT: u16 = 7700;

#[derive(Debug, Clone)]
pub struct Config {
    pub path: Option<PathBuf>,
    pub runtime: RuntimeConfig,
    pub model_connections: Vec<ModelConnection>,
    pub admin: AdminConfig,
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
    /// 管理员停止实例时等待回执的秒数，超时后页面可以强制停止。
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_secs: u64,
    /// 仅 `driver = "sim"`：收到 console 消息后自动回复。
    #[serde(default)]
    pub sim_echo: bool,
    #[serde(default = "default_runsc")]
    pub runsc: PathBuf,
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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default = "default_bridge")]
    pub bridge: String,
    #[serde(default = "default_subnet")]
    pub subnet: IpNet,
    #[serde(default = "default_cni_bin_dir")]
    pub cni_bin_dir: PathBuf,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bridge: default_bridge(),
            subnet: default_subnet(),
            cni_bin_dir: default_cni_bin_dir(),
        }
    }
}

fn default_runsc() -> PathBuf {
    PathBuf::from("/usr/local/bin/runsc")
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
fn default_bridge() -> String {
    "aos0".into()
}
fn default_subnet() -> IpNet {
    "10.88.0.0/16".parse().expect("valid subnet")
}
fn default_cni_bin_dir() -> PathBuf {
    PathBuf::from("/usr/lib/cni")
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            driver: Driver::default(),
            base_systems: default_base_systems(),
            stop_timeout_secs: default_stop_timeout(),
            sim_echo: false,
            runsc: default_runsc(),
            tools_dir: default_tools_dir(),
            images_dir: default_images_dir(),
            foreground_timeout_secs: default_foreground_timeout(),
            message_grace_secs: default_message_grace(),
            network: NetworkConfig::default(),
        }
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("/var/lib/agent-os")
}
fn default_base_systems() -> Vec<String> {
    vec!["debian-13".into()]
}
fn default_stop_timeout() -> u64 {
    30
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    #[default]
    Runsc,
    Sim,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConnection {
    pub name: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// 接口类型：`openai` 或 `anthropic`。
    #[serde(default)]
    pub kind: ProviderKind,
    #[serde(default, skip_serializing)]
    pub base_url: Option<String>,
    /// 密钥来源。密钥本身不写入配置，也不出现在接口响应里。
    #[serde(default, skip_serializing)]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing)]
    pub api_key_file: Option<PathBuf>,
    #[serde(default = "default_context_tokens")]
    pub context_tokens: u64,
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Openai,
    Anthropic,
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

#[derive(Debug, Clone)]
pub struct AdminConfig {
    pub listen: Vec<SocketAddr>,
    pub public_origin: Vec<PublicOrigin>,
    pub tls: TlsMode,
    pub credentials: Option<Credentials>,
    /// 未配置或无法使用管理员账号的原因，显示在未配置页面和日志里。
    pub credentials_problem: Option<String>,
    pub session_idle_minutes: u64,
    pub session_max_hours: u64,
    pub trusted_proxies: Vec<IpNet>,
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
            listen,
            public_origin,
            tls,
            credentials,
            credentials_problem,
            session_idle_minutes: raw.session_idle_minutes.unwrap_or(720),
            session_max_hours: raw.session_max_hours.unwrap_or(168),
            trusted_proxies,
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
        let mut names = std::collections::HashSet::new();
        for c in &raw.model_connections {
            if !names.insert(c.name.clone()) {
                bail!("模型连接重名: {}", c.name);
            }
        }
        Ok(Self {
            path: None,
            runtime: raw.runtime,
            model_connections: raw.model_connections,
            admin,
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
    fn defaults_listen_everywhere_with_tls() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.admin.listen.len(), 2);
        assert_eq!(c.admin.tls, TlsMode::SelfSigned);
        assert!(c.admin.credentials.is_none());
        assert!(c.admin.startup_problem.is_none());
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
    fn origins_normalize() {
        let o = PublicOrigin::parse("HTTPS://Admin.Example.test:443/").unwrap();
        assert_eq!(o.origin(), "https://admin.example.test");
        let o = PublicOrigin::parse("https://[::1]:7700").unwrap();
        assert_eq!(o.origin(), "https://[::1]:7700");
        assert!(PublicOrigin::parse("https://a/b").is_err());
    }
}
