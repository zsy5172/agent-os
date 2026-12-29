//! `agent-os serve`：打开数据目录与数据库，核对实例，启动管理端并处理信号。

use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum_server::tls_rustls::RustlsConfig;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::signal::unix::{SignalKind, signal};

use crate::admin::{self, AppState};
use crate::backend::codex::account::{ProcessSpawner, Spawner};
use crate::backend::codex::{Backoff, Hub};
use crate::config::{Config, Driver, RuntimeConfig, TlsMode};
use crate::db;
use crate::lifecycle::Lifecycle;
use crate::manage::Control;
use crate::runtime::backend_cli::Subs;
use crate::runtime::host_api::Api;
use crate::runtime::{Manager, Settings};
use crate::store::Store;
use crate::supervisor::launcher::Launcher;
use crate::supervisor::multi::MultiLauncher;
use crate::supervisor::nodes::NodeRouter;
use crate::supervisor::{SandboxSupervisor, SimSupervisor, Supervisor};
use crate::tls::{self, SelfSigned};

/// 单独绑定一个地址。IPv6 套接字设置 `IPV6_V6ONLY`，使 `0.0.0.0` 与 `[::]` 可以同时监听。
pub fn bind(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    s.set_reuse_address(true)?;
    s.bind(&addr.into())?;
    s.listen(1024)?;
    Ok(s.into())
}

/// 数据目录的进程锁，防止两个服务同时操作同一批实例。
fn lock_data_dir(dir: &Path) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("agent-os.lock"))?;
    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| anyhow::anyhow!("数据目录 {} 已被另一个 agent-os 进程使用", dir.display()))?;
    Ok(f)
}

pub struct Runtime {
    pub store: Arc<Store>,
    pub life: Arc<Lifecycle>,
    pub sim: Option<Arc<SimSupervisor>>,
    pub sup: Arc<dyn Supervisor>,
    /// 模型循环与提醒计时器，由调用方在核对实例之后 `spawn`。
    pub manager: Arc<Manager>,
    /// 管理端与宿主接口共用的管理代码（17）。
    pub ctl: Arc<Control>,
    pub api: Arc<Api>,
    /// Codex 账号进程与执行环境（13）。没有 `[codex]` 时为空。
    pub hub: Option<Arc<Hub>>,
    /// L2 子会话（13）。没有 `[codex]` 时为空。
    pub subs: Option<Arc<Subs>>,
}

/// 打开数据库并建立驱动与生命周期。须在 Tokio 运行时内调用。
pub fn open_runtime(cfg: &Config) -> Result<Runtime> {
    let sandbox = match cfg.runtime.driver {
        // 本机执行关闭时不检查也不创建启动器（18）。
        Driver::Real => Sandbox::Real(
            cfg.nodes
                .local
                .then(|| Arc::new(MultiLauncher::for_config(&cfg.runtime)) as Arc<dyn Launcher>),
        ),
        Driver::Sim => Sandbox::Sim,
    };
    open_runtime_inner(cfg, sandbox, default_spawner(cfg))
}

/// 沙箱驱动的选择。`Real` 带本机启动器，本机执行关闭时为空（18）。
enum Sandbox {
    Sim,
    Real(Option<Arc<dyn Launcher>>),
}

fn default_spawner(cfg: &Config) -> Option<Arc<dyn Spawner>> {
    cfg.codex
        .clone()
        .map(|c| Arc::new(ProcessSpawner::new(c)) as Arc<dyn Spawner>)
}

/// 同 [`open_runtime`]，沙箱驱动使用给定的启动器（测试用进程启动器）。
/// `None` 表示模拟驱动。
pub fn open_runtime_with(cfg: &Config, launcher: Option<Arc<dyn Launcher>>) -> Result<Runtime> {
    open_runtime_codex(cfg, launcher, default_spawner(cfg))
}

/// 同 [`open_runtime_with`]，Codex 账号进程用给定的启动方式（测试用模拟 app-server）。
/// 没有 `[codex]` 时忽略 `spawner`。
pub fn open_runtime_codex(
    cfg: &Config,
    launcher: Option<Arc<dyn Launcher>>,
    spawner: Option<Arc<dyn Spawner>>,
) -> Result<Runtime> {
    let sandbox = match launcher {
        Some(l) => Sandbox::Real(Some(l)),
        None => Sandbox::Sim,
    };
    open_runtime_inner(cfg, sandbox, spawner)
}

fn open_runtime_inner(
    cfg: &Config,
    sandbox: Sandbox,
    spawner: Option<Arc<dyn Spawner>>,
) -> Result<Runtime> {
    let data = &cfg.runtime.data_dir;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data)
        .with_context(|| format!("无法创建数据目录 {}", data.display()))?;
    let target = cfg.database.target(data)?;
    let conn = db::open(&target)?;
    let store = Arc::new(Store::new(conn, data));
    let api = Api::new(store.clone());
    let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut router = None;
    // 硬件流的本机一端用的启动器（24）。
    let mut hw_launcher: Option<Arc<dyn Launcher>> = None;
    let (sup, sim): (Arc<dyn Supervisor>, _) = match sandbox {
        Sandbox::Real(l) => {
            // 本机执行关闭时不用本机启动器，本机实例报告 node_offline（18）。
            let local = match l.filter(|_| cfg.nodes.local) {
                Some(l) => {
                    if let Some(p) = l.problem() {
                        tracing::error!("沙箱驱动不可用：{p}。本机实例无法启动");
                    }
                    Some(l)
                }
                None => {
                    tracing::info!("本机执行已关闭（[nodes] local = false）");
                    None
                }
            };
            hw_launcher = local.clone();
            let r = NodeRouter::new(store.clone(), local);
            router = Some(r.clone());
            let s = SandboxSupervisor::new(
                store.clone(),
                r,
                api.clone(),
                events_tx,
                std::time::Duration::from_secs(cfg.runtime.ready_timeout_secs),
            );
            (s as Arc<dyn Supervisor>, None)
        }
        Sandbox::Sim => {
            if !cfg.nodes.local {
                bail!("模拟驱动只模拟本机节点，不能和 [nodes] local = false 同时使用");
            }
            let s = Arc::new(SimSupervisor::new(&store, cfg.runtime.sim_echo));
            (s.clone() as Arc<dyn Supervisor>, Some(s))
        }
    };
    let life = Lifecycle::new(
        store.clone(),
        sup.clone(),
        Duration::from_secs(cfg.runtime.stop_timeout_secs),
    );
    api.set_lifecycle(&life);
    let ctl = Control::new(store.clone(), life.clone(), cfg.clone());
    if let Some(r) = router {
        ctl.set_nodes(r);
    }
    if cfg.nodes.local {
        let subnet = resolve_local_subnet(&store, cfg)?;
        crate::supervisor::network::write_subnet(data, &subnet)?;
        let n = store.adopt_legacy_addresses(&subnet)?;
        if n > 0 {
            tracing::info!("{n} 个实例沿用了原来的地址作为固定地址");
        }
    }
    let node_hub = crate::node::hub::NodeHub::open(store.clone(), data, cfg.nodes.address_pool)?;
    wire_relay(&store, cfg, ctl_router(&ctl), &node_hub);
    node_hub.set_events(Arc::new(NodeWiring {
        router: ctl_router(&ctl),
        life: Arc::downgrade(&life),
    }));
    store.set_workspaces(Arc::new(NodeWorkspaces {
        store: Arc::downgrade(&store),
        hub: Arc::downgrade(&node_hub),
    }));
    {
        let sim = cfg.runtime.driver == Driver::Sim || sim.is_some();
        let mut rt = cfg.runtime.clone();
        if sim {
            rt.driver = Driver::Sim;
        }
        let local = (cfg.nodes.local && (sim || hw_launcher.is_some()))
            .then(|| crate::hardware::link::endpoint(&rt, hw_launcher.clone()));
        let links = crate::manage::hwlink::HwLinks::new(
            store.clone(),
            Arc::downgrade(&node_hub),
            local,
            cfg.nodes.local,
        );
        let weak = Arc::downgrade(&ctl);
        links.spawn(move |node| weak.upgrade().and_then(|c| c.hardware_catalog(node)));
        let kick = Arc::downgrade(&links);
        life.on_booted(move || {
            if let Some(l) = kick.upgrade() {
                l.kick();
            }
        });
        ctl.set_hw_links(links);
    }
    ctl.set_node_hub(node_hub);
    api.set_control(&ctl);
    life.listen(events_rx);
    let peer_limit = i64::try_from(cfg.messages.peer_per_hour).unwrap_or(i64::MAX);
    let manager = Manager::new(
        store.clone(),
        sup.clone(),
        Settings {
            models: std::sync::RwLock::new(cfg.model_connections.clone()),
            foreground_timeout: Duration::from_secs(cfg.runtime.foreground_timeout_secs),
            message_grace: Duration::from_secs(cfg.runtime.message_grace_secs),
            peer_limit,
        },
    )?;
    let (hub, subs) = match (&cfg.codex, spawner) {
        (Some(c), Some(sp)) => {
            let hub = Hub::new(
                store.clone(),
                sup.clone(),
                c.clone(),
                sp,
                Backoff::default(),
            );
            if let Some(p) = hub.unavailable() {
                tracing::error!("Codex 后端不可用：{p}");
            } else if let Some(p) = hub.problem() {
                tracing::warn!("Codex 后端有问题：{p}");
            }
            manager.set_codex(hub.clone(), peer_limit);
            let subs = Subs::new(store.clone(), hub.clone(), peer_limit);
            api.set_backends(&subs);
            ctl.set_codex(hub.clone(), subs.clone());
            (Some(hub), Some(subs))
        }
        _ => (None, None),
    };
    Ok(Runtime {
        store,
        life,
        sim,
        sup,
        manager,
        ctl,
        api,
        hub,
        subs,
    })
}

/// 按配置准备 TLS。`Ok(None)` 表示明文。
pub fn tls_config(cfg: &Config) -> Result<Option<Arc<rustls::ServerConfig>>> {
    match &cfg.admin.tls {
        TlsMode::Off => Ok(None),
        TlsMode::Files { cert, key } => Ok(Some(tls::load_files(cert, key)?)),
        TlsMode::SelfSigned => {
            let ss = SelfSigned::new(&cfg.runtime.data_dir);
            let (cert, key, fresh) = ss.ensure()?;
            let fp = tls::fingerprint(&cert)?;
            if fresh {
                tracing::info!("已生成自签名证书，指纹 {fp}");
            } else {
                tracing::info!("管理端证书指纹 {fp}");
            }
            Ok(Some(tls::server_config(&cert, &key)?))
        }
    }
}

/// 离线更换管理推送密钥。进程锁保证不会有并发发送或另一条轮换命令。
pub fn rotate_push_keys(config_path: &Path) -> Result<()> {
    let cfg = Config::load(config_path)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cfg.runtime.data_dir)?;
    let _lock = lock_data_dir(&cfg.runtime.data_dir)?;
    let target = cfg.database.target(&cfg.runtime.data_dir)?;
    let _db_lock = db::lock(&target)?;
    crate::admin::push::rotate_key(&cfg.runtime.data_dir)?;
    db::open(&target)?.execute(
        "INSERT INTO admin_audit (at, source_addr, action, result, detail, actor)
         VALUES (?1, 'local', 'push.rotate_keys', 'success', '{}', 'cli')",
        [crate::util::now()],
    )?;
    Ok(())
}

/// 运行宿主服务，直到收到停止信号。返回启动时的 `[runtime]`，供退出后处理本机的实例。
pub async fn run(config_path: &Path) -> Result<RuntimeConfig> {
    let cfg = Config::load(config_path)?;
    let _lock = {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cfg.runtime.data_dir)?;
        lock_data_dir(&cfg.runtime.data_dir)?
    };
    // PostgreSQL 用咨询锁保证同一 schema 只有一个服务；SQLite 已由数据目录锁保证。
    let _db_lock = db::lock(&cfg.database.target(&cfg.runtime.data_dir)?)?;
    let _ = rustls::crypto::CryptoProvider::install_default((*tls::provider()).clone());
    let rt = open_runtime(&cfg)?;
    // 管理端不等实例启动完：先处理数据库里中断的操作，实例在后台核对，一个起得慢不会让整个
    // 管理页打不开。模型循环只在沙箱接回或启动之后才开始，各实例互不等待。
    let plan = rt.life.begin_reconcile()?;
    rt.manager.spawn();
    let (life, subs) = (rt.life.clone(), rt.subs.clone());
    let mut recovery = tokio::spawn(async move {
        life.finish_reconcile(plan).await?;
        // 子会话按代次判断是否脱离，所以等本机实例都换代之后再启动。
        if let Some(subs) = subs {
            subs.start_all();
        }
        anyhow::Ok(())
    });
    let mut recovered = false;
    // 即时消息入口（22）。
    crate::im::register_builtin(&rt.ctl.im);
    let _im = crate::im::Gateway::spawn(rt.ctl.clone());
    let state = AppState::new(rt.ctl.clone());
    crate::admin::push::start(&state);
    spawn_purge(rt.ctl.clone());

    let mut handles = Vec::new();
    let mut listening = Vec::new();
    let mut rustls_cfg: Option<RustlsConfig> = None;
    if let Some(p) = &cfg.admin.startup_problem {
        tracing::error!("管理端未启动：{p}。实例照常运行");
    } else {
        if let Some(p) = &cfg.admin.credentials_problem {
            tracing::warn!("管理员账号不可用：{p}");
        }
        rustls_cfg = match tls_config(&cfg) {
            Ok(Some(c)) => Some(RustlsConfig::from_config(c)),
            Ok(None) => None,
            Err(e) => {
                tracing::error!("管理端 TLS 无法使用：{e:#}。管理端未启动");
                None
            }
        };
        let tls_ok = rustls_cfg.is_some() || cfg.admin.tls == TlsMode::Off;
        if tls_ok {
            let app = admin::router(state.clone());
            for addr in cfg.admin.listen.clone() {
                match bind(addr) {
                    Ok(l) => {
                        tracing::info!(
                            "管理端监听 {}://{addr}",
                            if rustls_cfg.is_some() {
                                "https"
                            } else {
                                "http"
                            }
                        );
                        let handle = axum_server::Handle::new();
                        handles.push(handle.clone());
                        listening.push(l.local_addr()?);
                        let app = app.clone();
                        let t = rustls_cfg.clone();
                        let nh = rt.ctl.node_hub().cloned();
                        tokio::spawn(async move {
                            if let Err(e) = admin::serve(l, t, app, handle, nh).await {
                                tracing::error!("管理端监听 {addr} 停止：{e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("无法监听 {addr}：{e}"),
                }
            }
            if handles.is_empty() {
                tracing::error!("管理端没有可用的监听地址");
            } else {
                admin::pages::Pages::start(&state, rustls_cfg.clone(), &listening);
            }
        }
    }

    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut renew = tokio::time::interval(Duration::from_secs(24 * 3600));
    renew.tick().await;
    loop {
        tokio::select! {
            _ = hup.recv() => reload(config_path, &state, rustls_cfg.as_ref(), &rt.manager),
            _ = renew.tick() => renew_self_signed(&state, rustls_cfg.as_ref()),
            r = &mut recovery, if !recovered => {
                r.context("核对实例时中断")??;
                recovered = true;
            }
            _ = term.recv() => break,
            _ = int.recv() => break,
        }
    }
    tracing::info!("正在停止服务");
    // 本机节点的 GPIO 输出先置为安全值（24）。
    crate::hardware::gpio::make_all_safe();
    // 硬件流经过本进程：先写完 U 盘再断开（24）。
    if let Some(l) = rt.ctl.hw_links() {
        l.shutdown().await;
    }
    if let Some(nh) = rt.ctl.node_hub() {
        nh.shutdown();
    }
    if let Some(hub) = &rt.hub {
        hub.shutdown().await;
    }
    for h in handles {
        h.graceful_shutdown(Some(Duration::from_secs(10)));
    }
    Ok(cfg.runtime)
}

/// 启动 5 分钟后和之后每小时清理一次旧记录（docs/implementation/retention.md）。
fn spawn_purge(ctl: Arc<Control>) {
    tokio::spawn(async move {
        let first = tokio::time::Instant::now() + Duration::from_secs(300);
        let mut tick = tokio::time::interval_at(first, Duration::from_secs(3600));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let ctl = ctl.clone();
            let run = move || {
                let cfg = ctl.config().retention.clone();
                ctl.store.purge(&cfg, chrono::Utc::now())
            };
            match tokio::task::spawn_blocking(run).await {
                Ok(Ok(p)) if p != Default::default() => tracing::info!(
                    "已清理旧记录：作业输出 {} 字节，会话记录 {} 条，附件 {} 个",
                    p.bytes,
                    p.rows,
                    p.files
                ),
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::warn!("清理旧记录失败：{e}"),
                Err(e) => tracing::warn!("清理旧记录中断：{e}"),
            }
        }
    });
}

/// `SIGHUP`：重新读取配置，模型连接立即生效。`listen`、`tls`、`[runtime]` 与
/// `[database]` 的变化需要重启服务。
fn reload(
    path: &Path,
    state: &Arc<AppState>,
    rustls_cfg: Option<&RustlsConfig>,
    manager: &Manager,
) {
    let new = match Config::load(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("重新加载配置失败，保留原配置：{e:#}");
            return;
        }
    };
    let old = state.config();
    if new.admin.listen != old.admin.listen
        || new.admin.tls != old.admin.tls
        || format!("{:?}", new.runtime) != format!("{:?}", old.runtime)
        || new.database != old.database
    {
        tracing::warn!("listen、tls、[runtime] 或 [database] 已修改，需要重启服务才能生效");
    }
    if let Some(p) = &new.admin.startup_problem {
        tracing::error!("新配置的 [admin] 有错误，保留原配置：{p}");
        return;
    }
    let mut merged = new;
    merged.admin.listen = old.admin.listen.clone();
    merged.admin.tls = old.admin.tls.clone();
    merged.runtime = old.runtime.clone();
    merged.database = old.database.clone();
    if let (TlsMode::Files { cert, key }, Some(rc)) = (&merged.admin.tls, rustls_cfg) {
        match tls::load_files(cert, key) {
            Ok(c) => {
                rc.reload_from_config(c);
                tracing::info!("已重新读取证书文件");
            }
            Err(e) => tracing::error!("读取证书文件失败，保留旧证书：{e:#}"),
        }
    }
    manager.set_models(merged.model_connections.clone());
    state.replace_config(merged);
    tracing::info!("配置已重新加载");
}

fn renew_self_signed(state: &Arc<AppState>, rustls_cfg: Option<&RustlsConfig>) {
    let cfg = state.config();
    let (TlsMode::SelfSigned, Some(rc)) = (&cfg.admin.tls, rustls_cfg) else {
        return;
    };
    let ss = SelfSigned::new(&cfg.runtime.data_dir);
    if !ss.needs_renewal() {
        return;
    }
    match ss
        .generate()
        .and_then(|(c, k)| Ok((tls::fingerprint(&c)?, tls::server_config(&c, &k)?)))
    {
        Ok((fp, sc)) => {
            rc.reload_from_config(sc);
            tracing::info!("已更换自签名证书，新指纹 {fp}");
        }
        Err(e) => tracing::error!("更换自签名证书失败：{e:#}"),
    }
}

/// `agent-os admin tls-fingerprint`。
pub fn print_fingerprint(config_path: &Path) -> Result<()> {
    let cfg = Config::load(config_path)?;
    let cert = match &cfg.admin.tls {
        TlsMode::Off => bail!("tls = \"off\"，管理端不使用证书"),
        TlsMode::Files { cert, .. } => cert.clone(),
        TlsMode::SelfSigned => SelfSigned::new(&cfg.runtime.data_dir).cert_path(),
    };
    let pem = std::fs::read_to_string(&cert)
        .with_context(|| format!("无法读取证书 {}（服务首次启动时生成）", cert.display()))?;
    println!("{}", tls::fingerprint(&pem)?);
    Ok(())
}

fn ctl_router(ctl: &Control) -> Option<Arc<NodeRouter>> {
    ctl.node_router().cloned()
}

/// 节点会话到启动器路由和实例核对的连接（18、19 第 3 批）。
struct NodeWiring {
    router: Option<Arc<NodeRouter>>,
    life: std::sync::Weak<Lifecycle>,
}

impl crate::node::hub::NodeEvents for NodeWiring {
    fn connected(&self, node: &str, launcher: Arc<crate::node::remote::RemoteLauncher>) {
        if let Some(r) = &self.router {
            r.set_remote(node, Some(launcher));
        }
    }

    fn ready(&self, node: &str) {
        let Some(life) = self.life.upgrade() else {
            return;
        };
        let node = node.to_string();
        tokio::spawn(async move {
            if let Err(e) = life.reconcile_node(&node).await {
                tracing::warn!("核对节点 {node} 上的实例失败：{e:#}");
            }
        });
    }

    fn disconnected(&self, node: &str) {
        if let Some(r) = &self.router {
            r.set_remote(node, None);
        }
    }
}

/// 按实例所属节点打开工作区（18）。
struct NodeWorkspaces {
    store: std::sync::Weak<Store>,
    hub: std::sync::Weak<crate::node::hub::NodeHub>,
}

impl crate::memory::WorkspaceOpener for NodeWorkspaces {
    fn open(
        &self,
        inst: &crate::store::Instance,
    ) -> std::result::Result<Box<dyn crate::memory::WsOps>, crate::memory::MemoryError> {
        let store = self
            .store
            .upgrade()
            .ok_or_else(|| crate::memory::MemoryError::Unavailable("服务正在停止".into()))?;
        if inst.node_id == crate::supervisor::nodes::LOCAL {
            return Ok(Box::new(crate::memory::Workspace::open(
                &store.workspace_path(&inst.workspace_id),
            )?));
        }
        let launcher = self.hub.upgrade().and_then(|h| h.launcher(&inst.node_id));
        Ok(Box::new(crate::node::remote::RemoteWs {
            launcher,
            node: inst.node_id.clone(),
            instance: inst.id.clone(),
            workspace_id: inst.workspace_id.clone(),
            handle: tokio::runtime::Handle::current(),
        }))
    }
}

/// 本机节点的实例网段（20）：配置的 `subnet` > 数据库记录 > 从地址池分配。
/// 跨节点 TCP（20，第 5 批）：Main 的对接端；本机执行开启时还有本机的截获端。
fn wire_relay(
    store: &Arc<Store>,
    cfg: &Config,
    router: Option<Arc<NodeRouter>>,
    hub: &Arc<crate::node::hub::NodeHub>,
) {
    use crate::node::relay::{LocalDialer, LocalOwners, Relay};
    let local = router.as_ref().and_then(|r| r.local().cloned());
    let mesh = local
        .as_ref()
        .map(|_| crate::relay::Mesh::for_dir(&cfg.runtime.data_dir));
    let relay = Relay::new(store.clone(), mesh.clone(), &cfg.runtime.network.bridge);
    relay.set_hub(Arc::downgrade(hub));
    if let (Some(m), Some(l)) = (&mesh, local) {
        m.set_port(cfg.runtime.network.relay_port);
        m.set_owners(Arc::new(LocalOwners {
            store: store.clone(),
            launcher: l,
        }));
        m.set_dialer(Some(Arc::new(LocalDialer {
            relay: Arc::downgrade(&relay),
        })));
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&relay);
            h.spawn(async move {
                let mut t = tokio::time::interval(crate::node::hub::HEARTBEAT);
                loop {
                    t.tick().await;
                    match weak.upgrade() {
                        Some(r) => r.refresh_local().await,
                        None => break,
                    }
                }
            });
        }
    }
    if let Some(r) = router {
        r.set_relay(relay.clone());
    }
    hub.set_relay(relay);
}

fn resolve_local_subnet(store: &Store, cfg: &Config) -> Result<ipnet::IpNet> {
    use crate::supervisor::nodes::LOCAL;
    let recorded = store.node_subnet(LOCAL)?;
    if let Some(s) = cfg.runtime.network.subnet {
        if recorded.is_some_and(|r| r != s) {
            tracing::warn!("配置的实例网段 {s} 与记录的不同，改用配置的网段");
        }
        store
            .set_node_subnet(LOCAL, &s, true)
            .map_err(|e| anyhow::anyhow!("本机实例网段 {s} 不能使用：{e}"))?;
        return Ok(s);
    }
    if let Some(s) = recorded {
        let v = crate::node::netcheck::check_host(&s, &cfg.runtime.network.bridge, &[]);
        for c in &v.conflicts {
            tracing::warn!("本机实例网段 {s} 有冲突：{c}");
        }
        return Ok(s);
    }
    let pool = cfg.nodes.address_pool;
    loop {
        let Some(c) = store.next_subnet(LOCAL, &pool)? else {
            bail!("地址池 {pool} 里没有可用于本机的 /24 网段");
        };
        let v = crate::node::netcheck::check_host(&c, &cfg.runtime.network.bridge, &[]);
        if !v.conflicts.is_empty() {
            tracing::warn!("候选网段 {c} 与本机冲突：{}", v.conflicts.join("；"));
            store.reject_subnet(LOCAL, &c)?;
            continue;
        }
        if store.set_node_subnet(LOCAL, &c, false)? {
            tracing::info!("本机实例网段：{c}");
            return Ok(c);
        }
    }
}
