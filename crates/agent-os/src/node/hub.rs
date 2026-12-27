//! Main 端的节点入口：TLS 接入、注册、日常会话（19）。见 docs/implementation/nodes.md 第 2 批。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rustls::ServerConfig;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::compat::TokioAsyncReadCompatExt;

use super::endpoint;
use super::identity::{Identity, encode_key};
use super::mux::{Mode, Mux, Stream};
use super::wire::{self, Msg};
use crate::db::{OptionalExtension, params};
use crate::store::Store;
use crate::util::{now, sha256_hex};

/// 尚未完成 `join` 或 `hello` 的连接上限（自定）。
pub const MAX_PENDING: usize = 64;
/// 从接受连接到答复第一条请求的期限（自定）。
pub const AUTH_DEADLINE: Duration = Duration::from_secs(15);
// 离线期限的三分之一为 15 秒，给排队与链路抖动留出余量（A83）。
pub const HEARTBEAT: Duration = Duration::from_secs(10);
pub const DEAD_AFTER: Duration = Duration::from_secs(45);

pub const ENDPOINTS_KEY: &str = "node_endpoints";

enum Out {
    Msg(Box<Msg>),
    Close(&'static str),
    /// 受管子网表可能变了：重算，变了就发（第 5 批）。
    Tables,
}

struct Session {
    id: String,
    tx: mpsc::UnboundedSender<Out>,
    launcher: Arc<super::remote::RemoteLauncher>,
    /// 本次会话已收到第一份上报（之前不算可用）。
    reported: bool,
    mux: Mux,
    /// 本次会话选定的节点协议版本。
    protocol: u32,
}

/// 节点会话的变化，由服务接到启动器路由和实例核对（第 3 批）。
pub trait NodeEvents: Send + Sync {
    /// 会话建立：登记远端启动器。
    fn connected(&self, node: &str, launcher: Arc<super::remote::RemoteLauncher>);
    /// 会话的第一次上报已入库：可以核对这个节点上的实例。
    fn ready(&self, node: &str);
    /// 会话结束：撤下远端启动器。
    fn disconnected(&self, node: &str);
}

pub struct NodeHub {
    store: Arc<Store>,
    identity: Identity,
    tls: Arc<ServerConfig>,
    pending: Arc<Semaphore>,
    sessions: Mutex<HashMap<String, Session>>,
    /// 各节点心跳里报告的地址列表摘要。
    digests: Mutex<HashMap<String, String>>,
    /// 因没有共同的协议版本而连不上的节点和原因，连上后清除。
    refused: Mutex<HashMap<String, String>>,
    events: std::sync::OnceLock<Arc<dyn NodeEvents>>,
    /// 节点子网的地址池（20）。
    pool: ipnet::IpNet,
    /// 跨节点 TCP 的对接端（第 5 批）。
    relay: std::sync::OnceLock<Arc<super::relay::Relay>>,
    /// 心跳时间的后台写入，会话循环不等数据库。
    seen: super::seen::SeenWriter,
}

impl NodeHub {
    pub fn open(store: Arc<Store>, data_dir: &Path, pool: ipnet::IpNet) -> Result<Arc<Self>> {
        let identity =
            Identity::load_or_create(&data_dir.join("node-identity").join("key.pem"), "main")?;
        let tls = super::tls::server_config(&identity)?;
        let seen = super::seen::SeenWriter::start(Arc::downgrade(&store));
        Ok(Arc::new(Self {
            store,
            seen,
            identity,
            tls,
            pending: Arc::new(Semaphore::new(MAX_PENDING)),
            sessions: Mutex::new(HashMap::new()),
            digests: Mutex::new(HashMap::new()),
            refused: Mutex::new(HashMap::new()),
            events: std::sync::OnceLock::new(),
            pool,
            relay: std::sync::OnceLock::new(),
        }))
    }

    pub fn main_key(&self) -> String {
        self.identity.public_text()
    }

    pub fn main_key_raw(&self) -> [u8; 32] {
        self.identity.public_raw()
    }

    pub fn main_id(&self) -> String {
        self.identity.fingerprint()
    }

    pub fn tls_config(&self) -> Arc<ServerConfig> {
        self.tls.clone()
    }

    /// 取一个未认证连接的名额。满了返回 `None`，调用方立即关闭连接。
    pub fn permit(&self) -> Option<OwnedSemaphorePermit> {
        self.pending.clone().try_acquire_owned().ok()
    }

    pub fn set_events(&self, e: Arc<dyn NodeEvents>) {
        let _ = self.events.set(e);
    }

    /// 在线节点的远端启动器。
    pub fn launcher(&self, node: &str) -> Option<Arc<super::remote::RemoteLauncher>> {
        self.sessions
            .lock()
            .unwrap()
            .get(node)
            .map(|s| s.launcher.clone())
    }

    pub fn is_online(&self, node: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(node)
    }

    /// 本次会话使用的节点协议版本。
    pub fn protocol(&self, node: &str) -> Option<u32> {
        self.sessions.lock().unwrap().get(node).map(|s| s.protocol)
    }

    /// 节点最近一次连接因协议不兼容被拒绝的原因。
    pub fn refused(&self, node: &str) -> Option<String> {
        self.refused.lock().unwrap().get(node).cloned()
    }

    /// 节点在本次会话里已经上报过检查结果。
    pub fn has_reported(&self, node: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .get(node)
            .is_some_and(|s| s.reported)
    }

    pub fn reported_digest(&self, node: &str) -> Option<String> {
        self.digests.lock().unwrap().get(node).cloned()
    }

    /// 当前地址列表和摘要。
    pub fn endpoints(&self) -> Result<(Vec<String>, String)> {
        let list: Vec<String> = self
            .store
            .setting(ENDPOINTS_KEY)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let d = endpoint::digest(&list);
        Ok((list, d))
    }

    /// 地址列表修改后推送给所有会话。
    pub fn push_endpoints(&self) {
        let Ok((list, digest)) = self.endpoints() else {
            return;
        };
        for s in self.sessions.lock().unwrap().values() {
            let _ = s.tx.send(Out::Msg(Box::new(Msg::Endpoints {
                endpoints: list.clone(),
                endpoints_digest: digest.clone(),
            })));
        }
    }

    pub fn set_relay(&self, r: Arc<super::relay::Relay>) {
        let _ = self.relay.set(r);
    }

    pub fn relay(&self) -> Option<&Arc<super::relay::Relay>> {
        self.relay.get()
    }

    /// 在线节点的会话连接（对接端向目标节点开流）。
    pub fn mux(&self, node: &str) -> Option<Mux> {
        self.sessions
            .lock()
            .unwrap()
            .get(node)
            .map(|s| s.mux.clone())
    }

    /// 受管子网表可能变了：各会话重算，本机截获端也重取（第 5 批）。
    pub fn nudge_tables(&self) {
        for s in self.sessions.lock().unwrap().values() {
            let _ = s.tx.send(Out::Tables);
        }
        if let Some(r) = self.relay.get().cloned()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            h.spawn(async move { r.refresh_local().await });
        }
    }

    /// 关闭节点的当前会话（撤销时）。
    pub fn close_node(&self, node: &str, code: &'static str) {
        let removed = self.sessions.lock().unwrap().remove(node);
        if let Some(s) = removed {
            let _ = s.tx.send(Out::Close(code));
            if let Some(e) = self.events.get() {
                e.disconnected(node);
            }
        }
        self.digests.lock().unwrap().remove(node);
        if let Some(r) = self.relay.get() {
            r.close_node(node);
        }
        self.nudge_tables();
    }

    pub fn shutdown(&self) {
        let all: Vec<Session> = self
            .sessions
            .lock()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        for s in all {
            let _ = s.tx.send(Out::Close("shutdown"));
        }
    }

    /// 已经过 TLS 握手（直连入口）的连接。
    pub fn serve_tls<IO>(
        self: &Arc<Self>,
        tls: tokio_rustls::server::TlsStream<IO>,
        permit: OwnedSemaphorePermit,
        started: tokio::time::Instant,
    ) where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let me = self.clone();
        tokio::spawn(async move { me.run(tls, permit, started).await });
    }

    /// WSS 入口：在字节流上做节点 TLS 握手，再同直连。
    pub fn serve_io<IO>(self: &Arc<Self>, io: IO, permit: OwnedSemaphorePermit)
    where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let me = self.clone();
        tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            let acc = tokio_rustls::TlsAcceptor::from(me.tls.clone());
            let Ok(Ok(tls)) = tokio::time::timeout(AUTH_DEADLINE, acc.accept(io)).await else {
                return;
            };
            me.run(tls, permit, started).await;
        });
    }

    async fn run<IO>(
        self: Arc<Self>,
        tls: tokio_rustls::server::TlsStream<IO>,
        permit: OwnedSemaphorePermit,
        started: tokio::time::Instant,
    ) where
        IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let key = super::tls::peer_key(tls.get_ref().1.peer_certificates());
        let Some(key) = key else { return };
        let (mux, mut inbound, task) = Mux::spawn(tls.compat(), Mode::Server);
        let deadline = started + AUTH_DEADLINE;
        let first = tokio::time::timeout_at(deadline, async {
            let mut s = inbound.recv().await?;
            let m = wire::read(&mut s).await.ok()?;
            Some((s, m))
        })
        .await;
        let Ok(Some((mut ctl, msg))) = first else {
            mux.close().await;
            return;
        };
        let key_text = encode_key(&key);
        match msg {
            Msg::Join { .. } => {
                let reply = self.join(&key_text, &msg);
                let _ = tokio::time::timeout_at(deadline, wire::write(&mut ctl, &reply)).await;
                drop(permit);
                // 注册连接不建立会话。给对端一点时间读完答复。
                let _ = tokio::time::timeout(Duration::from_secs(2), wire::read(&mut ctl)).await;
                mux.close().await;
            }
            Msg::Hello { .. } => match self.hello(&key_text, &msg) {
                Ok((node, welcome)) => {
                    if tokio::time::timeout_at(deadline, wire::write(&mut ctl, &welcome))
                        .await
                        .is_err()
                    {
                        mux.close().await;
                        return;
                    }
                    drop(permit);
                    let (session, protocol) = match &welcome {
                        Msg::Welcome {
                            session_id,
                            protocol,
                            ..
                        } => (session_id.clone(), *protocol),
                        _ => unreachable!(),
                    };
                    let boot = match &msg {
                        Msg::Hello { boot_id, .. } => boot_id.clone(),
                        _ => String::new(),
                    };
                    self.session(node, session, protocol, boot, ctl, mux, inbound, task)
                        .await;
                }
                Err(reply) => {
                    let _ = tokio::time::timeout_at(deadline, wire::write(&mut ctl, &reply)).await;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), wire::read(&mut ctl)).await;
                    mux.close().await;
                }
            },
            other => {
                tracing::debug!("节点连接的第一条消息不是 join 或 hello：{}", other.kind());
                mux.close().await;
            }
        }
    }

    /// 注册（19）。只在答复里给出原因，日志不写令牌。
    fn join(&self, key: &str, msg: &Msg) -> Msg {
        let Msg::Join {
            protocol,
            invite_id,
            token,
            version,
            arch,
            hostname,
        } = msg
        else {
            unreachable!()
        };
        if let Err(why) = super::negotiate(protocol) {
            return Msg::error("protocol_unsupported", why);
        }
        match self.join_tx(key, invite_id, token, version, arch, hostname) {
            Ok(Ok(node_id)) => {
                tracing::info!("节点 {node_id} 已注册（邀请 {invite_id}）");
                Msg::Joined {
                    node_id,
                    main_id: self.main_id(),
                }
            }
            Ok(Err((code, m))) => Msg::error(code, m),
            Err(e) => {
                tracing::error!("节点注册失败：{e:#}");
                Msg::error("internal", "Main 内部错误")
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn join_tx(
        &self,
        key: &str,
        invite_id: &str,
        token: &str,
        version: &str,
        arch: &str,
        hostname: &str,
    ) -> Result<Result<String, (&'static str, &'static str)>> {
        let mut conn = self.store.conn();
        let tx = conn.transaction()?;
        type Row = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Row> = tx
            .query_row(
                "SELECT status, token_hash, expires_at, public_key, node_id
                 FROM node_invites WHERE id=?1",
                [invite_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let invalid = ("invite_invalid", "邀请无效");
        let Some((status, hash, expires, bound_key, bound_node)) = row else {
            return Ok(Err(invalid));
        };
        let given = sha256_hex(token.as_bytes());
        let ok = hash
            .as_deref()
            .is_some_and(|h| bool::from(h.as_bytes().ct_eq(given.as_bytes())));
        if !ok {
            return Ok(Err(invalid));
        }
        let t = now();
        let live = expires.as_deref().is_some_and(|e| t.as_str() < e);
        match status.as_str() {
            "used" => {
                return Ok(match (bound_key, bound_node) {
                    (Some(k), Some(n)) if k == key && live => Ok(n),
                    _ => Err(("invite_used", "邀请已经用过")),
                });
            }
            "revoked" => return Ok(Err(("invite_revoked", "邀请已撤销"))),
            "ready" if live => {}
            _ => return Ok(Err(("invite_expired", "邀请已过期"))),
        }
        let taken: Option<String> = tx
            .query_row("SELECT id FROM nodes WHERE public_key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        if taken.is_some() {
            return Ok(Err(("key_registered", "这把公钥已经注册过节点")));
        }
        let node_id = crate::util::random_id("node-");
        let n = tx.execute(
            "UPDATE node_invites SET status='used', public_key=?2, node_id=?3, updated_at=?4
             WHERE id=?1 AND status='ready'",
            params![invite_id, key, node_id, t],
        )?;
        if n != 1 {
            return Ok(Err(("invite_used", "邀请已经用过")));
        }
        let name: String = {
            let h: String = hostname
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect();
            if h.trim().is_empty() {
                node_id.clone()
            } else {
                h.trim().to_string()
            }
        };
        let clip = |s: &str| s.chars().take(64).collect::<String>();
        tx.execute(
            "INSERT INTO nodes (id, name, kind, status, public_key, arch, version, report,
               created_at, updated_at)
             VALUES (?1, ?2, 'remote', 'active', ?3, ?4, ?5, '{}', ?6, ?6)",
            params![node_id, name, key, clip(arch), clip(version), t],
        )?;
        tx.commit()?;
        Ok(Ok(node_id))
    }

    /// 日常连接的认证（19）。成功时登记会话并替换旧会话。
    fn hello(&self, key: &str, msg: &Msg) -> Result<(String, Msg), Box<Msg>> {
        let Msg::Hello {
            protocol,
            node_id,
            endpoints_digest,
            ..
        } = msg
        else {
            unreachable!()
        };
        let row: Option<(String, String)> = self
            .store
            .conn()
            .query_row(
                "SELECT id, status FROM nodes WHERE public_key=?1 AND kind='remote'",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                tracing::error!("查询节点失败：{e}");
                Box::new(Msg::error("internal", "Main 内部错误"))
            })?;
        let Some((id, status)) = row else {
            return Err(Box::new(Msg::error("node_unknown", "Main 不认识这个节点")));
        };
        if &id != node_id {
            return Err(Box::new(Msg::error("node_unknown", "Main 不认识这个节点")));
        }
        match status.as_str() {
            "active" => {}
            "left" => return Err(Box::new(Msg::error("node_left", "节点已退出"))),
            _ => return Err(Box::new(Msg::error("node_revoked", "节点已撤销"))),
        }
        let protocol = match super::negotiate(protocol) {
            Ok(v) => {
                self.refused.lock().unwrap().remove(&id);
                v
            }
            Err(why) => {
                tracing::warn!("节点 {id} 连不上：{why}");
                self.refused.lock().unwrap().insert(id, why.clone());
                return Err(Box::new(Msg::error("protocol_unsupported", why)));
            }
        };
        let (list, digest) = self.endpoints().map_err(|e| {
            tracing::error!("读取地址列表失败：{e:#}");
            Msg::error("internal", "Main 内部错误")
        })?;
        self.digests
            .lock()
            .unwrap()
            .insert(id.clone(), endpoints_digest.clone());
        let _ = self.store.conn().execute(
            "UPDATE nodes SET last_seen_at=?2 WHERE id=?1",
            params![id, now()],
        );
        let subnet = self
            .store
            .node_subnet(&id)
            .ok()
            .flatten()
            .map(|s| s.to_string());
        Ok((
            id.clone(),
            Msg::Welcome {
                protocol,
                session_id: crate::util::random_id("ses-"),
                node_id: id,
                endpoints: list,
                endpoints_digest: digest,
                subnet,
            },
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn session(
        self: Arc<Self>,
        node: String,
        session: String,
        protocol: u32,
        boot: String,
        ctl: Stream,
        mux: Mux,
        mut inbound: mpsc::Receiver<Stream>,
        task: tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let boot_id = Arc::new(Mutex::new((!boot.is_empty()).then_some(boot)));
        let launcher = Arc::new(super::remote::RemoteLauncher::new(
            &node,
            mux.clone(),
            boot_id.clone(),
        ));
        let old = self.sessions.lock().unwrap().insert(
            node.clone(),
            Session {
                id: session.clone(),
                tx,
                launcher: launcher.clone(),
                reported: false,
                mux: mux.clone(),
                protocol,
            },
        );
        if let Some(old) = old {
            let _ = old.tx.send(Out::Close("replaced"));
        }
        if let Some(e) = self.events.get() {
            e.connected(&node, launcher);
        }
        let mut reported = false;
        tracing::info!("节点 {node} 已连接（会话 {session}，节点协议 {protocol}）");
        let (mut rd, mut wr) = tokio::io::split(ctl);
        // 节点还没有确认的网段：提出候选（20，第 4 批）。
        if let Some(m) = self.next_offer(&node) {
            let _ = wire::write(&mut wr, &m).await;
        }
        // 受管子网表（第 5 批）。
        let mut sent_rev = String::new();
        if let Some(m) = self.table_msg(&mut sent_rev) {
            let _ = wire::write(&mut wr, &m).await;
        }
        // 读循环单独运行，写慢不阻塞读。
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
        let mut beat = tokio::time::interval(HEARTBEAT);
        beat.tick().await;
        let mut last = tokio::time::Instant::now();
        let mut task = task;
        let end_code: Option<&'static str> = loop {
            tokio::select! {
                r = in_rx.recv() => match r {
                    Some(Ok(m)) => {
                        last = tokio::time::Instant::now();
                        if !self.current(&node, &session) {
                            break None;
                        }
                        match m {
                            Msg::Heartbeat { endpoints_digest } => {
                                if let Some(d) = endpoints_digest {
                                    self.digests.lock().unwrap().insert(node.clone(), d);
                                }
                                self.seen.record(&node, now());
                            }
                            Msg::Report { version, arch, boot_id: b, base_systems, checks, instances, relay, hardware, daemon_protocol } => {
                                if !b.is_empty() {
                                    *boot_id.lock().unwrap() = Some(b.clone());
                                }
                                let report = json!({
                                    "boot_id": b,
                                    "base_systems": base_systems,
                                    "checks": checks,
                                    "instances": instances,
                                    "relay": relay,
                                    "hardware": hardware,
                                    "daemon_protocol": daemon_protocol,
                                    "reported_at": now(),
                                });
                                self.reported(&node, &version, &arch, &report);
                                if !reported {
                                    reported = true;
                                    if let Some(s) = self.sessions.lock().unwrap().get_mut(&node)
                                        && s.id == session
                                    {
                                        s.reported = true;
                                    }
                                    if let Some(e) = self.events.get() {
                                        e.ready(&node);
                                    }
                                }
                            }
                            Msg::SubnetResult { subnet, ok, reason } => {
                                let m = self.subnet_result(&node, &subnet, ok, &reason);
                                let confirmed = matches!(m, Some(Msg::Subnet { .. }));
                                if let Some(m) = m
                                    && wire::write(&mut wr, &m).await.is_err()
                                {
                                    break None;
                                }
                                if confirmed {
                                    self.nudge_tables();
                                }
                            }
                            Msg::Leave {} => {
                                let _ = self.store.conn().execute(
                                    "UPDATE nodes SET status='left', revoked_at=?2, updated_at=?2
                                     WHERE id=?1 AND status='active'",
                                    params![node, now()],
                                );
                                tracing::info!("节点 {node} 已退出");
                                let _ = wire::write(&mut wr, &Msg::Left {}).await;
                                break Some("left");
                            }
                            other => {
                                tracing::warn!("节点 {node} 发来不应出现的消息 {}", other.kind());
                                break None;
                            }
                        }
                    }
                    _ => break None,
                },
                o = rx.recv() => match o {
                    Some(Out::Msg(m)) => {
                        if wire::write(&mut wr, &m).await.is_err() {
                            break None;
                        }
                    }
                    Some(Out::Tables) => {
                        if let Some(m) = self.table_msg(&mut sent_rev)
                            && wire::write(&mut wr, &m).await.is_err()
                        {
                            break None;
                        }
                    }
                    Some(Out::Close(code)) => {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            wire::write(&mut wr, &Msg::Closing { code: code.into() }),
                        ).await;
                        break Some(code);
                    }
                    None => break None,
                },
                s = inbound.recv() => {
                    // 节点打开的流只用于跨节点 TCP（第 5 批），其他立即关闭。
                    match (s, self.relay.get()) {
                        (Some(s), Some(r)) => {
                            tokio::spawn(r.clone().serve(node.clone(), s));
                        }
                        (s, _) => drop(s),
                    }
                }
                _ = beat.tick() => {
                    if last.elapsed() >= DEAD_AFTER {
                        tracing::warn!("节点 {node} {} 秒没有消息，关闭会话", DEAD_AFTER.as_secs());
                        break Some("heartbeat_timeout");
                    }
                    if let Some(m) = self.table_msg(&mut sent_rev)
                        && wire::write(&mut wr, &m).await.is_err()
                    {
                        break None;
                    }
                    if tokio::time::timeout(
                        HEARTBEAT,
                        wire::write(&mut wr, &Msg::Heartbeat { endpoints_digest: None }),
                    ).await.map(|r| r.is_err()).unwrap_or(true) {
                        break None;
                    }
                }
                _ = &mut task => break None,
            }
        };
        reader.abort();
        mux.close().await;
        let ended = {
            let mut s = self.sessions.lock().unwrap();
            if s.get(&node).is_some_and(|x| x.id == session) {
                s.remove(&node);
                true
            } else {
                false
            }
        };
        if ended && end_code == Some("heartbeat_timeout") {
            self.queue_heartbeat_timeout(&node, &session);
        }
        if ended && let Some(e) = self.events.get() {
            e.disconnected(&node);
        }
        if ended && let Some(r) = self.relay.get() {
            r.close_node(&node);
        }
        tracing::info!(
            "节点 {node} 的会话 {session} 已结束{}",
            end_code.map(|c| format!("（{c}）")).unwrap_or_default()
        );
    }

    fn queue_heartbeat_timeout(&self, node: &str, session: &str) {
        fn queue(store: &crate::store::Store, node: &str, session: &str) -> crate::db::Result<()> {
            let mut conn = store.conn();
            let tx = conn.transaction()?;
            let active: i64 = tx.query_row(
                "SELECT COUNT(*) FROM nodes WHERE id=?1 AND status='active'",
                [node],
                |r| r.get(0),
            )?;
            if active != 0 {
                crate::admin::push::queue_event(
                    &tx,
                    &format!("node-heartbeat:{session}"),
                    None,
                    "node_offline",
                )?;
            }
            tx.commit()
        }
        if let Err(e) = queue(&self.store, node, session) {
            tracing::warn!("无法记录节点心跳超时通知：{e}");
        }
    }

    /// 表的修订号与上次发给这个会话的不同时，给出 `subnets`。
    fn table_msg(&self, sent: &mut String) -> Option<Msg> {
        let r = self.relay.get()?;
        let (revision, subnets) = r.table();
        if revision == *sent {
            return None;
        }
        *sent = revision.clone();
        Some(Msg::Subnets { revision, subnets })
    }

    /// 给还没有网段的节点挑下一个候选。
    pub(crate) fn next_offer(&self, node: &str) -> Option<Msg> {
        if self.store.node_subnet(node).ok()?.is_some() {
            return None;
        }
        match self.store.next_subnet(node, &self.pool) {
            Ok(Some(s)) => Some(Msg::SubnetOffer {
                subnet: s.to_string(),
            }),
            Ok(None) => {
                tracing::warn!("地址池 {} 里没有可给节点 {node} 的网段", self.pool);
                None
            }
            Err(e) => {
                tracing::warn!("为节点 {node} 选网段失败：{e}");
                None
            }
        }
    }

    /// 节点对候选网段的答复：成功时记下并确认，冲突时换下一个候选。
    pub(crate) fn subnet_result(
        &self,
        node: &str,
        subnet: &str,
        ok: bool,
        reason: &str,
    ) -> Option<Msg> {
        let s: ipnet::IpNet = subnet.parse().ok()?;
        if !ok {
            tracing::warn!("节点 {node} 不能使用网段 {s}：{reason}");
            let _ = self.store.reject_subnet(node, &s);
            return self.next_offer(node);
        }
        match self.store.set_node_subnet(node, &s, false) {
            Ok(true) => {
                tracing::info!("节点 {node} 的实例网段：{s}");
                Some(Msg::Subnet {
                    subnet: s.to_string(),
                })
            }
            // 已有网段（并发确认过）：把已记录的发给节点。
            Ok(false) => self
                .store
                .node_subnet(node)
                .ok()
                .flatten()
                .map(|s| Msg::Subnet {
                    subnet: s.to_string(),
                }),
            Err(e) => {
                tracing::warn!("节点 {node} 的网段 {s} 不能记下：{e}");
                self.next_offer(node)
            }
        }
    }

    fn current(&self, node: &str, session: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .get(node)
            .is_some_and(|s| s.id == session)
    }

    /// 上报同步写库：随后按库里的检查结果核对节点上的实例。
    fn reported(&self, node: &str, version: &str, arch: &str, report: &Value) {
        let t = now();
        let res = self.store.conn().execute(
            "UPDATE nodes SET last_seen_at=?2, version=?3, arch=?4, report=?5, updated_at=?2
             WHERE id=?1",
            params![
                node,
                t,
                version.chars().take(64).collect::<String>(),
                arch.chars().take(64).collect::<String>(),
                report.to_string()
            ],
        );
        if let Err(e) = res {
            tracing::warn!("更新节点 {node} 失败：{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_offers_skip_conflicts_and_confirm() {
        let fx = crate::testutil::fixture();
        fx.store
            .conn()
            .execute(
                "INSERT INTO nodes (id, name, kind, status, created_at, updated_at)
                 VALUES ('node-a', 'a', 'remote', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .unwrap();
        let local: ipnet::IpNet = "10.90.0.0/24".parse().unwrap();
        fx.store.set_node_subnet("local", &local, false).unwrap();
        let hub = NodeHub::open(
            fx.store.clone(),
            fx.dir.path(),
            "10.90.0.0/16".parse().unwrap(),
        )
        .unwrap();
        let Some(Msg::SubnetOffer { subnet: s1 }) = hub.next_offer("node-a") else {
            panic!("应提出候选");
        };
        assert_eq!(s1, "10.90.1.0/24");
        // 节点报告冲突（例如 VPN）：换下一个候选。
        let Some(Msg::SubnetOffer { subnet: s2 }) =
            hub.subnet_result("node-a", &s1, false, "经 tun0 的路由重叠")
        else {
            panic!("应换候选");
        };
        assert_eq!(s2, "10.90.2.0/24");
        let Some(Msg::Subnet { subnet }) = hub.subnet_result("node-a", &s2, true, "") else {
            panic!("应确认");
        };
        assert_eq!(subnet, s2);
        assert_eq!(
            fx.store.node_subnet("node-a").unwrap().unwrap().to_string(),
            s2
        );
        // 已确认后不再提出候选；重连时 welcome 带上它。
        assert!(hub.next_offer("node-a").is_none());
    }
}
