//! Node 端：`join`、`serve`、`leave`、`set-endpoint` 和本机检查（19）。见 docs/implementation/nodes.md 第 2 批。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::compat::TokioAsyncReadCompatExt;

use super::endpoint::{self, Endpoint};
use super::identity::{self, Identity};
use super::invite::Invite;
use super::mux::{Mode, Mux, Stream};
use super::wire::{self, Check, Msg};
use super::{PROTOCOLS, arch};
use crate::config::RuntimeConfig;

/// 明确被拒、不应重连时的退出码（自定）。
pub const EXIT_REJECTED: u8 = 78;
pub const SERVICE: &str = "agent-os-node.service";

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const REPORT_EVERY: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Main 明确拒绝，节点不应重连。
#[derive(Debug, thiserror::Error)]
#[error("Main 拒绝了这个节点（{code}）：{message}")]
pub struct Rejected {
    pub code: String,
    pub message: String,
}

fn rejecting(code: &str) -> bool {
    matches!(
        code,
        "node_unknown"
            | "node_revoked"
            | "node_left"
            | "protocol_unsupported"
            | "invite_invalid"
            | "invite_used"
            | "invite_revoked"
            | "invite_expired"
            | "key_registered"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub main_key: String,
    pub main_id: String,
    pub node_id: String,
    pub endpoints: Vec<String>,
    pub last_good: Option<String>,
    /// Main 确认的实例网段（20，第 4 批）。
    #[serde(default)]
    pub subnet: Option<String>,
}

/// 读取配置文件的 `[runtime]`，其他节不使用。文件不存在时用默认值。
pub fn load_runtime(path: &Path) -> Result<RuntimeConfig> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(RuntimeConfig::default()),
        Err(e) => return Err(e).with_context(|| format!("无法读取配置文件 {}", path.display())),
    };
    let v: toml::Table = toml::from_str(&text).context("配置文件格式错误")?;
    let mut rt: RuntimeConfig = match v.get("runtime") {
        None => RuntimeConfig::default(),
        Some(r) => r.clone().try_into().context("配置文件的 [runtime] 有误")?,
    };
    if let Some(h) = v.get("hardware") {
        rt.hardware = h.clone().try_into().context("配置文件的 [hardware] 有误")?;
    }
    Ok(rt)
}

pub struct NodeEnv {
    pub rt: RuntimeConfig,
    pub roots: Arc<rustls::RootCertStore>,
    /// 本机启动器。为空时按配置建立（测试注入进程启动器）。
    pub launcher: Option<Arc<dyn crate::supervisor::launcher::Launcher>>,
    /// 支持的节点协议版本和程序版本，测试用来扮演其他版本的节点。
    pub protocols: Vec<u32>,
    pub version: String,
}

impl NodeEnv {
    pub fn new(rt: RuntimeConfig) -> Self {
        Self {
            rt,
            roots: Arc::new(endpoint::system_roots()),
            launcher: None,
            protocols: PROTOCOLS.to_vec(),
            version: super::version().to_string(),
        }
    }

    fn executor(&self) -> Result<Arc<super::serve::Executor>> {
        let launcher = match &self.launcher {
            Some(l) => l.clone(),
            None => Arc::new(crate::supervisor::multi::MultiLauncher::for_config(
                &self.rt,
            )) as Arc<dyn crate::supervisor::launcher::Launcher>,
        };
        let exec = super::serve::Executor::new(&self.rt, launcher)?;
        let mesh = self.mesh();
        mesh.set_port(self.rt.network.relay_port);
        mesh.set_owners(exec.clone());
        Ok(exec)
    }

    /// 本机的截获端（20，第 5 批）。
    pub fn mesh(&self) -> Arc<crate::relay::Mesh> {
        crate::relay::Mesh::for_dir(&self.rt.data_dir)
    }

    pub fn dir(&self) -> PathBuf {
        self.rt.data_dir.join("node")
    }

    fn key_path(&self) -> PathBuf {
        self.dir().join("key.pem")
    }

    fn binding_path(&self) -> PathBuf {
        self.dir().join("binding.json")
    }

    pub fn binding(&self) -> Result<Option<Binding>> {
        match std::fs::read(self.binding_path()) {
            Ok(b) => Ok(Some(
                serde_json::from_slice(&b).context("节点绑定文件格式错误")?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("无法读取节点绑定"),
        }
    }

    pub fn save_binding(&self, b: &Binding) -> Result<()> {
        let data = serde_json::to_vec_pretty(b)?;
        identity::write_private_file(&self.binding_path(), &data)
    }

    pub fn identity(&self) -> Result<Identity> {
        Identity::load_or_create(&self.key_path(), "node")
    }
}

enum DialError {
    Rejected(Rejected),
    Retry(String),
}

impl From<Rejected> for DialError {
    fn from(r: Rejected) -> Self {
        DialError::Rejected(r)
    }
}

struct Conn {
    mux: Mux,
    inbound: mpsc::Receiver<Stream>,
    task: tokio::task::JoinHandle<()>,
    ctl: Stream,
}

/// 连接一个地址，完成节点 TLS，发出第一条请求并读答复。
async fn connect(
    env: &NodeEnv,
    id: &Identity,
    main_key: [u8; 32],
    ep: &str,
    first: &Msg,
) -> Result<(Conn, Msg), DialError> {
    let parsed = Endpoint::parse(ep).map_err(DialError::Retry)?;
    let io = endpoint::dial(&parsed, &env.roots, CONNECT_TIMEOUT)
        .await
        .map_err(|e| DialError::Retry(format!("{ep}：{e}")))?;
    let cfg = super::tls::client_config(id, main_key)
        .map_err(|e| DialError::Retry(format!("TLS 配置：{e}")))?;
    let fut = async {
        let name = rustls::pki_types::ServerName::try_from("agent-os-main").expect("name");
        let tls = tokio_rustls::TlsConnector::from(cfg)
            .connect(name, io)
            .await
            .map_err(|e| format!("{ep}：节点 TLS 握手失败：{e}"))?;
        let (mux, inbound, task) = Mux::spawn(tls.compat(), Mode::Client);
        let mut ctl = mux.open().await.map_err(|e| format!("{ep}：{e}"))?;
        wire::write(&mut ctl, first)
            .await
            .map_err(|e| format!("{ep}：{e}"))?;
        let reply = wire::read(&mut ctl)
            .await
            .map_err(|e| format!("{ep}：{e}"))?;
        Ok::<_, String>((
            Conn {
                mux,
                inbound,
                task,
                ctl,
            },
            reply,
        ))
    };
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, fut).await {
        Err(_) => Err(DialError::Retry(format!("{ep}：握手超时"))),
        Ok(Err(e)) => Err(DialError::Retry(e)),
        Ok(Ok((conn, Msg::Error { code, message }))) => {
            conn.mux.close().await;
            if rejecting(&code) {
                Err(Rejected { code, message }.into())
            } else {
                Err(DialError::Retry(format!(
                    "{ep}：Main 答复 {code}：{message}"
                )))
            }
        }
        Ok(Ok(v)) => Ok(v),
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// `agent-os node join`。
pub async fn join(env: &NodeEnv, text: &str) -> Result<Binding> {
    let invite = Invite::decode(text.trim()).map_err(|e| anyhow::anyhow!("邀请无效：{e}"))?;
    let main_key = identity::decode_key(&invite.main_key).context("邀请里的 Main 公钥无效")?;
    if let Some(b) = env.binding()? {
        if b.main_key == invite.main_key {
            println!("这台机器已经加入这个 Main（节点 {}）。", b.node_id);
            return Ok(b);
        }
        bail!("这台机器已经加入另一个 Main，请先执行 agent-os node leave");
    }
    // 身份在第一次连接前写盘，回包丢失后重试取回同一个节点 ID。
    let id = env.identity()?;
    let req = Msg::Join {
        protocol: env.protocols.clone(),
        invite_id: invite.invite_id.clone(),
        token: invite.token.clone(),
        version: env.version.clone(),
        arch: arch().to_string(),
        hostname: hostname(),
    };
    let mut errors = Vec::new();
    for ep in &invite.endpoints {
        match connect(env, &id, main_key, ep, &req).await {
            Ok((conn, Msg::Joined { node_id, main_id })) => {
                conn.mux.close().await;
                if main_id != identity::fingerprint(&main_key) {
                    bail!("Main 答复的标识与邀请不符");
                }
                let b = Binding {
                    main_key: invite.main_key.clone(),
                    main_id,
                    node_id,
                    endpoints: invite.endpoints.clone(),
                    last_good: Some(ep.clone()),
                    subnet: None,
                };
                env.save_binding(&b)?;
                println!("已加入 Main，节点 ID：{}", b.node_id);
                // 24：默认开放全部硬件，所有者可在本机收紧。
                println!(
                    "加入即同意 Main 的管理员使用接在这台机器上的硬件（USB 设备、串口、I²C、GPIO）。\n\
                     可在 /etc/agent-os/agent-os.toml 的 [hardware] 里收紧，改后重启节点服务生效。"
                );
                return Ok(b);
            }
            Ok((conn, other)) => {
                conn.mux.close().await;
                errors.push(format!("{ep}：Main 答复了 {}", other.kind()));
            }
            Err(DialError::Rejected(r)) => return Err(r.into()),
            Err(DialError::Retry(e)) => errors.push(e),
        }
    }
    bail!("邀请里的地址都连不上：\n  {}", errors.join("\n  "))
}

/// 先试上次成功且仍在列表里的地址，再按顺序试其余。
pub fn dial_order(b: &Binding) -> Vec<String> {
    let mut v = Vec::with_capacity(b.endpoints.len());
    if let Some(l) = &b.last_good
        && b.endpoints.contains(l)
    {
        v.push(l.clone());
    }
    for e in &b.endpoints {
        if !v.contains(e) {
            v.push(e.clone());
        }
    }
    v
}

fn jitter(d: Duration) -> Duration {
    let f = 0.75 + rand::random::<f64>() * 0.5;
    d.mul_f64(f)
}

/// `agent-os node serve`。只在被明确拒绝或出错时返回。
pub async fn serve(env: &NodeEnv) -> Result<()> {
    let id = env.identity()?;
    let exec = env.executor()?;
    // 只重启 Node 时 Main 的 bridge 会自行重连，不一定再次调用 adopt。
    if env.launcher.is_none()
        && exec.bindings().values().any(|b| b.address.is_some())
        && env.rt.data_dir.join("netns").is_dir()
    {
        let network = crate::supervisor::network::Network::new(&env.rt.network, &env.rt.data_dir);
        if let Err(e) = network.resume().await {
            tracing::warn!("节点恢复网络失败：{e:#}");
        }
    }
    let mut backoff = Duration::from_secs(1);
    loop {
        let Some(b) = env.binding()? else {
            bail!("这台机器还没有加入 Main，请先执行 agent-os node join");
        };
        let main_key = identity::decode_key(&b.main_key).context("绑定里的 Main 公钥无效")?;
        let hello = Msg::Hello {
            protocol: env.protocols.clone(),
            node_id: b.node_id.clone(),
            version: env.version.clone(),
            arch: arch().to_string(),
            boot_id: boot_id(),
            endpoints_digest: endpoint::digest(&b.endpoints),
        };
        let mut connected = false;
        for ep in dial_order(&b) {
            match connect(env, &id, main_key, &ep, &hello).await {
                Ok((
                    conn,
                    Msg::Welcome {
                        endpoints,
                        subnet,
                        protocol,
                        ..
                    },
                )) => {
                    let mut nb = env.binding()?.unwrap_or(b.clone());
                    if !endpoints.is_empty() && endpoint::validate(&endpoints).is_ok() {
                        nb.endpoints = endpoints;
                    }
                    nb.last_good = Some(ep.clone());
                    env.save_binding(&nb)?;
                    if let Some(s) = subnet {
                        save_subnet(env, &s)?;
                    }
                    tracing::info!("已连接 Main：{ep}（节点协议 {protocol}）");
                    connected = true;
                    backoff = Duration::from_secs(1);
                    match session(env, &exec, conn, protocol).await {
                        Ok(()) => tracing::warn!("与 Main 的连接中断，重新连接"),
                        Err(r) => {
                            // 节点被撤销或已退出：GPIO 输出先置为安全值（24）。
                            crate::hardware::gpio::make_all_safe();
                            return Err(r.into());
                        }
                    }
                    break;
                }
                Ok((conn, other)) => {
                    conn.mux.close().await;
                    tracing::warn!("{ep}：Main 答复了 {}", other.kind());
                }
                // 更新任何一边后就能接上：保留身份、实例和数据，继续重连（09）。
                Err(DialError::Rejected(r)) if r.code == "protocol_unsupported" => {
                    tracing::warn!("{ep}：{}", r.message);
                }
                Err(DialError::Rejected(r)) => {
                    crate::hardware::gpio::make_all_safe();
                    return Err(r.into());
                }
                Err(DialError::Retry(e)) => tracing::warn!("{e}"),
            }
        }
        if !connected {
            let d = jitter(backoff);
            tracing::info!("所有地址都连不上，{:.1} 秒后重试", d.as_secs_f64());
            tokio::time::sleep(d).await;
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

/// 保持一次会话。连接中断返回 `Ok`，被撤销或已退出返回 `Rejected`。
async fn session(
    env: &NodeEnv,
    exec: &Arc<super::serve::Executor>,
    conn: Conn,
    protocol: u32,
) -> Result<(), Rejected> {
    let Conn {
        mux,
        mut inbound,
        mut task,
        ctl,
    } = conn;
    let (mut rd, mut wr) = tokio::io::split(ctl);
    let (in_tx, mut in_rx) = mpsc::channel::<Result<Msg, wire::WireError>>(16);
    let reader = tokio::spawn(async move {
        loop {
            let r = wire::read(&mut rd).await;
            let end = r.is_err();
            if in_tx.send(r).await.is_err() || end {
                break;
            }
        }
    });
    // 会话结束（含任务被中止）时撤下拨号器，不让它拖住会话连接。
    struct ClearDialer(Arc<crate::relay::Mesh>);
    impl Drop for ClearDialer {
        fn drop(&mut self) {
            self.0.set_dialer(None);
        }
    }
    let mesh = env.mesh();
    mesh.set_dialer(Some(Arc::new(MuxDialer { mux: mux.clone() })));
    let _clear = ClearDialer(mesh);
    let digest = |env: &NodeEnv| {
        env.binding()
            .ok()
            .flatten()
            .map(|b| endpoint::digest(&b.endpoints))
    };
    let mut beat = tokio::time::interval(super::hub::HEARTBEAT);
    let mut report = tokio::time::interval(REPORT_EVERY);
    // 大镜像检查可能很慢，和心跳、控制帧及新流并行处理。多个上报请求可以合并。
    let mut inspection = std::pin::pin!(checks(&env.rt));
    let mut inspecting = false;
    let mut last = tokio::time::Instant::now();
    // 插拔通知：500 毫秒内的变化合并成一次上报（24）。
    let mut uevents = crate::hardware::monitor::Monitor::open().ok();
    let mut hw_last = hardware_catalog(env).await;
    let result = loop {
        tokio::select! {
            changed = async {
                match uevents.as_mut() {
                    Some(m) => m.next_change().await,
                    None => std::future::pending().await,
                }
            } => {
                if !changed {
                    uevents = None;
                    continue;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Some(m) = uevents.as_mut() {
                    m.drain();
                }
                let now = hardware_catalog(env).await;
                if now != hw_last && !inspecting {
                    hw_last = now;
                    inspection.set(checks(&env.rt));
                    inspecting = true;
                }
            }
            _ = report.tick(), if !inspecting => {
                inspection.set(checks(&env.rt));
                inspecting = true;
            }
            result = &mut inspection, if inspecting => {
                inspecting = false;
                let m = build_report(result, exec, env, protocol).await;
                if wire::write(&mut wr, &m).await.is_err() {
                    break Ok(());
                }
            }
            _ = beat.tick() => {
                if last.elapsed() >= super::hub::DEAD_AFTER {
                    tracing::warn!("Main {} 秒没有消息", super::hub::DEAD_AFTER.as_secs());
                    break Ok(());
                }
                let m = Msg::Heartbeat { endpoints_digest: digest(env) };
                let w = tokio::time::timeout(super::hub::HEARTBEAT, wire::write(&mut wr, &m)).await;
                if !matches!(w, Ok(Ok(()))) {
                    break Ok(());
                }
            }
            r = in_rx.recv() => match r {
                Some(Ok(m)) => {
                    last = tokio::time::Instant::now();
                    match m {
                        Msg::Heartbeat { .. } => {}
                        Msg::Endpoints { endpoints, .. } => {
                            if let Err(e) = save_endpoints(env, endpoints) {
                                tracing::warn!("保存 Main 地址失败：{e:#}");
                            }
                            let m = Msg::Heartbeat { endpoints_digest: digest(env) };
                            if wire::write(&mut wr, &m).await.is_err() {
                                break Ok(());
                            }
                        }
                        Msg::SubnetOffer { subnet } => {
                            let reply = offer_result(env, &subnet).await;
                            if wire::write(&mut wr, &reply).await.is_err() {
                                break Ok(());
                            }
                        }
                        Msg::Subnet { subnet } => {
                            if let Err(e) = save_subnet(env, &subnet) {
                                tracing::warn!("保存实例网段失败：{e:#}");
                            }
                            if !inspecting {
                                report.reset_immediately();
                            }
                        }
                        Msg::Subnets { revision, subnets } => {
                            apply_table(env, revision, subnets).await;
                            if !inspecting {
                                report.reset_immediately();
                            }
                        }
                        Msg::Closing { code } => {
                            tracing::warn!("Main 关闭了会话（{code}）");
                            if code == "revoked" || code == "left" {
                                break Err(Rejected {
                                    message: if code == "revoked" { "节点已撤销".into() } else { "节点已退出".into() },
                                    code: format!("node_{code}"),
                                });
                            }
                            break Ok(());
                        }
                        Msg::Error { code, message } => {
                            tracing::warn!("Main 报错 {code}：{message}");
                            break Ok(());
                        }
                        other => {
                            tracing::warn!("Main 发来不应出现的消息 {}", other.kind());
                            break Ok(());
                        }
                    }
                }
                _ => break Ok(()),
            },
            s = inbound.recv() => match s {
                // Main 打开的流：每个请求单独处理（第 3 批）。
                Some(s) => {
                    tokio::spawn(exec.clone().handle(s));
                }
                None => break Ok(()),
            },
            _ = &mut task => break Ok(()),
        }
    };
    reader.abort();
    mux.close().await;
    result
}

/// Main 的地址（检查网段时用）。
async fn main_addrs(env: &NodeEnv) -> Vec<std::net::IpAddr> {
    let Ok(Some(b)) = env.binding() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ep in &b.endpoints {
        let (host, port) = match Endpoint::parse(ep) {
            Ok(Endpoint::Direct { host, port }) | Ok(Endpoint::Wss { host, port, .. }) => {
                (host, port)
            }
            Err(_) => continue,
        };
        if let Ok(Ok(it)) = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        {
            out.extend(it.map(|a| a.ip()));
        }
    }
    out
}

async fn verdict(env: &NodeEnv, subnet: &ipnet::IpNet) -> super::netcheck::Verdict {
    let main = main_addrs(env).await;
    super::netcheck::check_host(subnet, &env.rt.network.bridge, &main)
}

async fn offer_result(env: &NodeEnv, subnet: &str) -> Msg {
    let (ok, reason) = match subnet.parse::<ipnet::IpNet>() {
        Ok(s) => {
            let v = verdict(env, &s).await;
            (v.conflicts.is_empty(), v.conflicts.join("；"))
        }
        Err(_) => (false, "网段无效".into()),
    };
    Msg::SubnetResult {
        subnet: subnet.to_string(),
        ok,
        reason,
    }
}

fn save_subnet(env: &NodeEnv, subnet: &str) -> Result<()> {
    let s: ipnet::IpNet = subnet.parse().context("Main 发来的网段无效")?;
    let Some(mut b) = env.binding()? else {
        return Ok(());
    };
    if b.subnet.as_deref() != Some(subnet) {
        b.subnet = Some(subnet.to_string());
        env.save_binding(&b)?;
    }
    crate::supervisor::network::write_subnet(&env.rt.data_dir, &s)
}

/// 检查项 `subnet`：已确认的网段是否与本机冲突（20）。
async fn subnet_check(env: &NodeEnv) -> Check {
    let s = env.binding().ok().flatten().and_then(|b| b.subnet);
    let Some(s) = s.and_then(|s| s.parse::<ipnet::IpNet>().ok()) else {
        return fail("subnet", "Main 还没有分配实例网段".into());
    };
    let v = verdict(env, &s).await;
    if v.conflicts.is_empty() {
        let mut detail = s.to_string();
        if !v.warnings.is_empty() {
            detail = format!("{detail}（{}）", v.warnings.join("；"));
        }
        ok("subnet", detail)
    } else {
        fail("subnet", format!("{s}：{}", v.conflicts.join("；")))
    }
}

fn save_endpoints(env: &NodeEnv, list: Vec<String>) -> Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    endpoint::validate(&list).map_err(|e| anyhow::anyhow!(e))?;
    let Some(mut b) = env.binding()? else {
        return Ok(());
    };
    b.endpoints = list;
    env.save_binding(&b)
}

/// 本机检查（19）。
pub async fn checks(rt: &RuntimeConfig) -> (Vec<Check>, Vec<String>) {
    let mut out = Vec::new();
    let tools = ["bin/agent", "bin/bash"]
        .iter()
        .try_for_each(|name| -> Result<()> {
            let path = rt.tools_dir.join(name);
            if !executable(&path) {
                bail!("找不到可执行文件 {}", path.display());
            }
            crate::supervisor::rootfs::check_elf(std::fs::File::open(&path)?)
                .with_context(|| path.display().to_string())
        });
    out.push(match tools {
        Ok(()) => ok("tools", rt.tools_dir.display().to_string()),
        Err(e) => fail("tools", format!("{e:#}")),
    });
    let cni = &rt.network.cni_bin_dir;
    let missing: Vec<&str> = ["bridge", "static"]
        .into_iter()
        .filter(|p| !executable(&cni.join(p)))
        .collect();
    out.push(if missing.is_empty() {
        ok("cni", cni.display().to_string())
    } else {
        fail(
            "cni",
            format!("{} 缺少 {}", cni.display(), missing.join("、")),
        )
    });
    let probe = rt.data_dir.join("node").join(".write-test");
    let w = std::fs::DirBuilder::new()
        .recursive(true)
        .create(rt.data_dir.join("node"))
        .and_then(|_| std::fs::write(&probe, b"ok"))
        .and_then(|_| std::fs::remove_file(&probe));
    out.push(match w {
        Ok(()) => ok("data_dir", rt.data_dir.display().to_string()),
        Err(e) => fail("data_dir", format!("{}：{e}", rt.data_dir.display())),
    });
    // 运行方式（25）。模拟驱动不检查本机，与 Main 的本机节点相同。
    let rt2 = rt.clone();
    let cs = tokio::task::spawn_blocking(move || match rt2.driver {
        crate::config::Driver::Sim => crate::supervisor::isolation::simulated(&rt2),
        crate::config::Driver::Real => crate::supervisor::isolation::checks(&rt2),
    });
    if let Ok(cs) = cs.await {
        out.extend(cs);
    }
    let mut bases = Vec::new();
    for name in &rt.base_systems {
        let archive = crate::supervisor::rootfs::archive_path(&rt.images_dir, name);
        match tokio::task::spawn_blocking(move || crate::supervisor::rootfs::check_arch(&archive?))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
        {
            Ok(_) => {
                bases.push(name.clone());
                out.push(ok(&format!("base_system:{name}"), String::new()));
            }
            Err(e) => out.push(fail(&format!("base_system:{name}"), format!("{e:#}"))),
        }
    }
    (out, bases)
}

fn ok(name: &str, detail: String) -> Check {
    Check {
        name: name.into(),
        ok: true,
        detail,
    }
}

fn fail(name: &str, detail: String) -> Check {
    Check {
        name: name.into(),
        ok: false,
        detail,
    }
}

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 本机硬件的识别结果（24）。
async fn hardware_catalog(env: &NodeEnv) -> serde_json::Value {
    let cfg = env.rt.hardware.clone();
    let sim = env.rt.driver == crate::config::Driver::Sim;
    tokio::task::spawn_blocking(move || crate::hardware::catalog(&cfg, sim).to_value())
        .await
        .unwrap_or(serde_json::Value::Null)
}

async fn build_report(
    (mut checks, base_systems): (Vec<Check>, Vec<String>),
    exec: &super::serve::Executor,
    env: &NodeEnv,
    protocol: u32,
) -> Msg {
    checks.push(subnet_check(env).await);
    let mesh = env.mesh();
    let t = mesh.table();
    if !t.revision.is_empty() {
        // 随上报重新核对远端子网的冲突（20：路由变化后复查）。
        apply_table(env, t.revision.clone(), t.remote).await;
    }
    Msg::Report {
        version: env.version.clone(),
        arch: arch().to_string(),
        boot_id: boot_id(),
        base_systems,
        checks,
        instances: exec.report().await,
        relay: Some(env.mesh().report()),
        hardware: Some(hardware_catalog(env).await),
        daemon_protocol: if protocol >= super::WITH_DAEMON_PROTOCOL {
            daemon_protocol(&env.rt).await
        } else {
            None
        },
    }
}

/// 工具目录里的 `agent` 支持的宿主与 daemon 协议范围。旧的工具没有这个命令，读不出时
/// 返回 `None`。
async fn daemon_protocol(rt: &RuntimeConfig) -> Option<(u32, u32)> {
    let out = tokio::process::Command::new(rt.tools_dir.join("bin/agent"))
        .arg("protocol")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(5), out)
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let (min, max) = text.trim().split_once(' ')?;
    let (min, max) = (min.parse().ok()?, max.parse().ok()?);
    (out.status.success() && min <= max).then_some((min, max))
}

/// 应用 Main 发来的受管子网表：除本节点外的都是远端子网，逐个核对冲突。
async fn apply_table(env: &NodeEnv, revision: String, subnets: Vec<crate::relay::Managed>) {
    let me = env
        .binding()
        .ok()
        .flatten()
        .map(|b| b.node_id)
        .unwrap_or_default();
    let mine = env.binding().ok().flatten().and_then(|b| b.subnet);
    let remote: Vec<crate::relay::Managed> = subnets
        .into_iter()
        .filter(|m| m.node != me && Some(m.subnet.to_string()) != mine)
        .collect();
    let mut conflicts = Vec::new();
    for m in &remote {
        let v = verdict(env, &m.subnet).await;
        if !v.conflicts.is_empty() {
            conflicts.push(crate::relay::Conflict {
                subnet: m.subnet,
                reason: v.conflicts.join("；"),
            });
        }
    }
    let changed = env
        .mesh()
        .set_table(crate::relay::Table {
            revision,
            remote,
            conflicts,
        })
        .await;
    if changed {
        tracing::info!("跨节点转发：{}", env.mesh().report());
    }
}

/// 经节点会话把截获的连接交给 Main（第 5 批）。
struct MuxDialer {
    mux: Mux,
}

#[async_trait::async_trait]
impl crate::relay::Dialer for MuxDialer {
    async fn dial(
        &self,
        instance: &str,
        epoch: i64,
        dst: std::net::SocketAddrV4,
    ) -> std::result::Result<crate::relay::Link, String> {
        let mut s = self.mux.open().await.map_err(|e| e.to_string())?;
        let req = super::rpc::Req::Dial {
            instance: instance.to_string(),
            epoch,
            address: *dst.ip(),
            port: dst.port(),
        };
        super::rpc::write_json(&mut s, &req)
            .await
            .map_err(|e| e.to_string())?;
        let reply: super::rpc::Reply =
            tokio::time::timeout(crate::relay::DIAL_TIMEOUT, super::rpc::read_json(&mut s))
                .await
                .map_err(|_| "Main 没有及时答复".to_string())?
                .map_err(|e| e.to_string())?;
        match reply {
            super::rpc::Reply::Ok(_) => Ok(crate::relay::Link::plain(Box::new(s))),
            super::rpc::Reply::Error(e) => Err(format!("{e:?}")),
        }
    }
}

/// 关闭受管实例。关机失败时保留绑定，让所有者可以重试。
pub async fn stop_instances(env: &NodeEnv) -> Result<()> {
    let bound = super::serve::load_bindings(&env.rt.data_dir)?;
    if bound.is_empty() {
        return Ok(());
    }
    let exec = env.executor()?;
    for rid in exec.launcher.running()? {
        let Some(inst) = crate::supervisor::nodes::instance_of(&rid) else {
            continue;
        };
        if !bound.contains_key(inst) {
            continue;
        }
        exec.launcher.kill(&rid, false).await?;
        tokio::time::timeout(Duration::from_secs(env.rt.stop_timeout_secs), async {
            while !exec.launcher.state(&rid).await.is_gone() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .with_context(|| format!("等待 {rid} 关机超时，已保留节点绑定"))?;
        exec.launcher.destroy(inst, &rid).await;
    }
    Ok(())
}

/// `agent-os node leave`：尽力通知 Main，再删除绑定和身份。
pub async fn leave(env: &NodeEnv) -> Result<bool> {
    let Some(b) = env.binding()? else {
        bail!("这台机器没有加入 Main");
    };
    let id = env.identity()?;
    let main_key = identity::decode_key(&b.main_key).context("绑定里的 Main 公钥无效")?;
    let hello = Msg::Hello {
        protocol: env.protocols.clone(),
        node_id: b.node_id.clone(),
        version: env.version.clone(),
        arch: arch().to_string(),
        boot_id: boot_id(),
        endpoints_digest: endpoint::digest(&b.endpoints),
    };
    let notified = tokio::time::timeout(Duration::from_secs(5), async {
        for ep in dial_order(&b) {
            let Ok((conn, Msg::Welcome { .. })) = connect(env, &id, main_key, &ep, &hello).await
            else {
                continue;
            };
            let Conn { mux, mut ctl, .. } = conn;
            let mut ok = false;
            if wire::write(&mut ctl, &Msg::Leave {}).await.is_ok() {
                loop {
                    match wire::read(&mut ctl).await {
                        Ok(Msg::Left {}) => {
                            ok = true;
                            break;
                        }
                        Ok(_) => continue,
                        Err(_) => break,
                    }
                }
            }
            mux.close().await;
            if ok {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    let _ = std::fs::remove_file(env.binding_path());
    let _ = std::fs::remove_file(env.key_path());
    Ok(notified)
}

/// `agent-os node set-endpoint`：把地址放到列表最前面。
pub fn set_endpoint(env: &NodeEnv, ep: &str) -> Result<Binding> {
    Endpoint::parse(ep).map_err(|e| anyhow::anyhow!(e))?;
    let Some(mut b) = env.binding()? else {
        bail!("这台机器还没有加入 Main");
    };
    b.endpoints.retain(|e| e != ep);
    b.endpoints.insert(0, ep.to_string());
    b.endpoints.truncate(endpoint::MAX_ENDPOINTS);
    env.save_binding(&b)?;
    Ok(b)
}

/// 以 root 运行且有 `systemctl` 时管理节点服务。
pub fn can_manage_service() -> bool {
    rustix::process::geteuid().is_root()
        && std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("systemctl").is_file()))
}

pub fn systemctl(args: &[&str]) -> Result<()> {
    let st = std::process::Command::new("systemctl")
        .args(args)
        .status()
        .context("无法运行 systemctl")?;
    if !st.success() {
        bail!("systemctl {} 失败：{st}", args.join(" "));
    }
    Ok(())
}
