//! Main 的对接端（20，第 5 批）：核对来源和目标，打开到目标节点的流，在两条流之间搬运。
//! 网页端口（pages.md）也从这里连到实例。
//! 见 docs/implementation/nodes.md 的“一次连接”和“关闭和失效”。

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::hub::NodeHub;
use super::mux::Stream;
use super::rpc::{self, ErrorBody, Reply, Req};
use crate::relay::{Conflict, DIAL_TIMEOUT, Link, MAX_FLOWS, Managed, Mesh, Owners, Table};
use crate::store::{Instance, Network, Store};
use crate::supervisor::launcher::{Launcher, SandboxState};
use crate::supervisor::nodes::LOCAL;

struct Flow {
    ends: [(String, i64); 2],
    nodes: [String; 2],
    cancel: Arc<Notify>,
}

pub struct Relay {
    store: Arc<Store>,
    hub: OnceLock<Weak<NodeHub>>,
    /// Main 本机的截获端（本机执行开启时）。
    local: Option<Arc<Mesh>>,
    bridge: String,
    flows: Mutex<HashMap<u64, Flow>>,
    next: AtomicU64,
    limits: Mutex<HashMap<String, Arc<Semaphore>>>,
}

struct Guard {
    relay: Weak<Relay>,
    id: u64,
    _permits: Vec<OwnedSemaphorePermit>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(r) = self.relay.upgrade() {
            r.flows.lock().unwrap().remove(&self.id);
        }
    }
}

fn unavailable(m: impl Into<String>) -> Reply {
    Reply::Error(ErrorBody::Unavailable { message: m.into() })
}

impl Relay {
    pub fn new(store: Arc<Store>, local: Option<Arc<Mesh>>, bridge: &str) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub: OnceLock::new(),
            local,
            bridge: bridge.to_string(),
            flows: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            limits: Mutex::new(HashMap::new()),
        })
    }

    pub fn set_hub(&self, hub: Weak<NodeHub>) {
        let _ = self.hub.set(hub);
    }

    pub fn local_mesh(&self) -> Option<&Arc<Mesh>> {
        self.local.as_ref()
    }

    /// 当前的受管子网表和修订号。
    pub fn table(&self) -> (String, Vec<Managed>) {
        let list = self
            .store
            .managed_subnets(self.local.is_some())
            .unwrap_or_default();
        (crate::relay::revision(&list), list)
    }

    /// 把表交给本机的截获端，核对本机的冲突（服务里每 15 秒一次）。
    pub async fn refresh_local(&self) {
        let Some(mesh) = &self.local else {
            return;
        };
        let (revision, list) = self.table();
        let remote: Vec<Managed> = list.into_iter().filter(|m| m.node != LOCAL).collect();
        let conflicts = remote
            .iter()
            .filter_map(|m| {
                let v = super::netcheck::check_host(&m.subnet, &self.bridge, &[]);
                (!v.conflicts.is_empty()).then(|| Conflict {
                    subnet: m.subnet,
                    reason: v.conflicts.join("；"),
                })
            })
            .collect();
        mesh.set_table(Table {
            revision,
            remote,
            conflicts,
        })
        .await;
    }

    fn limit(&self, node: &str) -> Arc<Semaphore> {
        self.limits
            .lock()
            .unwrap()
            .entry(node.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_FLOWS)))
            .clone()
    }

    /// 来源节点已确认的截获：上报的修订号和截获的子网。
    fn confirmed(&self, node: &str) -> (String, Vec<String>) {
        let v: Value = if node == LOCAL {
            match &self.local {
                Some(m) => m.report(),
                None => Value::Null,
            }
        } else {
            self.store
                .get_node(node)
                .map(|n| n.report["relay"].clone())
                .unwrap_or(Value::Null)
        };
        let rev = v["revision"].as_str().unwrap_or_default().to_string();
        let list = v["intercept"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        (rev, list)
    }

    /// 对接一条截获的连接：核对后连到目标，返回目标一端的流。
    pub async fn dial(
        self: &Arc<Self>,
        source: &str,
        instance: &str,
        epoch: i64,
        dst: SocketAddrV4,
    ) -> Result<Link, String> {
        let src = self
            .store
            .get_instance(instance)
            .map_err(|_| "来源实例不存在".to_string())?;
        if src.node_id != source
            || !src.enabled
            || src.archived
            || src.epoch != epoch
            || src.runtime_applied.network != Network::Lan
        {
            return Err("来源实例不符".into());
        }
        let tid = self
            .store
            .instance_by_address(&dst.ip().to_string())
            .map_err(|e| e.to_string())?
            .ok_or("目标地址没有实例")?;
        let tgt = self.store.get_instance(&tid).map_err(|e| e.to_string())?;
        if !reachable(&tgt) {
            return Err("目标实例没有运行".into());
        }
        if tgt.node_id == source {
            return Err("目标在来源节点上".into());
        }
        let tsub = self
            .store
            .node_subnet(&tgt.node_id)
            .map_err(|e| e.to_string())?
            .ok_or("目标节点没有网段")?;
        if !tsub.contains(&std::net::IpAddr::V4(*dst.ip())) {
            return Err("目标地址不在所属节点的网段里".into());
        }
        let (current, _) = self.table();
        let (rev, intercept) = self.confirmed(source);
        if rev != current || !intercept.contains(&tsub.to_string()) {
            return Err("来源节点还没有确认目标网段".into());
        }
        let permits = vec![
            self.limit(source)
                .try_acquire_owned()
                .map_err(|_| "来源节点的跨节点连接过多".to_string())?,
            self.limit(&tgt.node_id)
                .try_acquire_owned()
                .map_err(|_| "目标节点的跨节点连接过多".to_string())?,
        ];
        let io = self.connect_target(&tgt, dst).await?;
        let ends = [(src.id.clone(), src.epoch), (tgt.id.clone(), tgt.epoch)];
        let nodes = [source.to_string(), tgt.node_id.clone()];
        Ok(self.register(io, ends, nodes, permits))
    }

    /// 连到目标实例，返回分帧的流（见 `relay::pump`）。
    async fn connect_target(
        &self,
        tgt: &Instance,
        dst: SocketAddrV4,
    ) -> Result<crate::relay::Io, String> {
        Ok(if tgt.node_id == LOCAL {
            let mesh = self.local.as_ref().ok_or("本机执行已关闭")?.clone();
            let (tcp, permit) = mesh.connect(&tgt.id, tgt.epoch, dst).await?;
            // 本机目标：一对内存管道，另一端由本机截获端分帧搬运。
            let (mine, theirs) = tokio::io::duplex(crate::relay::MAX_CHUNK * 2);
            let ip = *dst.ip();
            tokio::spawn(async move {
                mesh.pipe(ip, tcp, Link::plain(Box::new(theirs)), permit)
                    .await
            });
            Box::new(mine)
        } else {
            let mux = self
                .hub
                .get()
                .and_then(Weak::upgrade)
                .and_then(|h| h.mux(&tgt.node_id))
                .ok_or("目标节点未连接")?;
            let mut s = mux.open().await.map_err(|e| e.to_string())?;
            let req = Req::Connect {
                instance: tgt.id.clone(),
                epoch: tgt.epoch,
                address: *dst.ip(),
                port: dst.port(),
            };
            rpc::write_json(&mut s, &req)
                .await
                .map_err(|e| e.to_string())?;
            let reply: Reply = tokio::time::timeout(DIAL_TIMEOUT, rpc::read_json(&mut s))
                .await
                .map_err(|_| "目标节点没有及时答复".to_string())?
                .map_err(|e| e.to_string())?;
            match reply {
                Reply::Ok(_) => Box::new(s),
                Reply::Error(e) => return Err(e.into_driver().to_string()),
            }
        })
    }

    /// 登记一条流：实例换代、节点断开时能找到并关闭它。
    fn register(
        self: &Arc<Self>,
        io: crate::relay::Io,
        ends: [(String, i64); 2],
        nodes: [String; 2],
        permits: Vec<OwnedSemaphorePermit>,
    ) -> Link {
        let cancel = Arc::new(Notify::new());
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.flows.lock().unwrap().insert(
            id,
            Flow {
                ends,
                nodes,
                cancel: cancel.clone(),
            },
        );
        Link {
            io,
            cancel,
            guard: Box::new(Guard {
                relay: Arc::downgrade(self),
                id,
                _permits: permits,
            }),
        }
    }

    /// Main 自己连到实例的一个端口（网页端口，pages.md）。返回的流丢弃时连接随即关闭。
    pub async fn open(self: &Arc<Self>, instance: &str, port: u16) -> Result<Conn, OpenError> {
        let tgt = self
            .store
            .get_instance(instance)
            .map_err(|e| OpenError::Failed(e.to_string()))?;
        if !reachable(&tgt) {
            return Err(OpenError::Stopped);
        }
        let ip: Ipv4Addr = tgt
            .address
            .as_deref()
            .and_then(|a| a.parse().ok())
            .ok_or(OpenError::Stopped)?;
        let permit = self
            .limit(&tgt.node_id)
            .try_acquire_owned()
            .map_err(|_| OpenError::Failed("这个节点上的连接过多".into()))?;
        let io = self
            .connect_target(&tgt, SocketAddrV4::new(ip, port))
            .await
            .map_err(OpenError::Failed)?;
        let end = (tgt.id.clone(), tgt.epoch);
        let link = self.register(
            io,
            [end.clone(), end],
            [tgt.node_id.clone(), tgt.node_id.clone()],
            vec![permit],
        );
        let (mine, mut theirs) = tokio::io::duplex(crate::relay::MAX_CHUNK * 2);
        let (gone, done) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let conn = Conn {
            io: mine,
            finished: false,
            gone: gone.clone(),
            done: done.clone(),
        };
        tokio::spawn(async move {
            // 整个移进来：只用到其中几项时，登记会在这里返回时就撤销。
            let mut link = link;
            let late = async {
                done.notified().await;
                tokio::time::sleep(CLOSE_WAIT).await;
            };
            let stop: [&Notify; 2] = [&link.cancel, &gone];
            tokio::select! {
                _ = crate::relay::pump(&mut theirs, &mut link.io, &stop) => {}
                _ = late => {}
            }
        });
        Ok(conn)
    }

    /// 关闭一端是 `instance` 且代次满足 `pred` 的流。
    pub fn close(&self, instance: &str, pred: impl Fn(i64) -> bool) {
        for f in self.flows.lock().unwrap().values() {
            if f.ends.iter().any(|(i, e)| i == instance && pred(*e)) {
                f.cancel.notify_one();
            }
        }
    }

    /// 关闭经过某个节点的流（撤销、会话结束时）。
    pub fn close_node(&self, node: &str) {
        for f in self.flows.lock().unwrap().values() {
            if f.nodes.iter().any(|n| n == node) {
                f.cancel.notify_one();
            }
        }
    }

    pub fn flow_count(&self) -> usize {
        self.flows.lock().unwrap().len()
    }

    /// 节点打开的流：只接受 `dial`。
    pub async fn serve(self: Arc<Self>, node: String, mut s: Stream) {
        let req: Req =
            match tokio::time::timeout(Duration::from_secs(15), rpc::read_json(&mut s)).await {
                Ok(Ok(r)) => r,
                _ => return,
            };
        let Req::Dial {
            instance,
            epoch,
            address,
            port,
        } = req
        else {
            let _ = rpc::write_json(&mut s, &Reply::invalid("节点只能打开 dial 流")).await;
            return;
        };
        match self
            .dial(&node, &instance, epoch, SocketAddrV4::new(address, port))
            .await
        {
            Ok(mut link) => {
                if rpc::write_json(&mut s, &Reply::Ok(Value::Null))
                    .await
                    .is_ok()
                {
                    crate::relay::splice(&mut s, &mut link.io, &[&link.cancel]).await;
                }
            }
            Err(e) => {
                tracing::debug!("节点 {node} 的 {instance} → {address}:{port} 未对接：{e}");
                let _ = rpc::write_json(&mut s, &unavailable(e)).await;
            }
        }
    }
}

/// 实例在运行，而且有固定地址可以连。
fn reachable(i: &Instance) -> bool {
    i.enabled
        && !i.archived
        && i.epoch > 0
        && i.runtime_id.is_some()
        && i.runtime_applied.network == Network::Lan
}

/// [`Relay::open`] 失败的原因。
#[derive(Debug)]
pub enum OpenError {
    /// 实例没有运行，或者没有网络。
    Stopped,
    Failed(String),
}

/// Main 用完连接后，等实例那边关闭的最长时间（自定）。
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Main 到实例端口的一条连接。先 `shutdown` 再丢弃时正常关闭，等实例那边也关；直接丢弃时重置。
/// 每次都重置的话，保持长连接的网页服务会反复记下“Connection reset”。
pub struct Conn {
    io: tokio::io::DuplexStream,
    finished: bool,
    gone: Arc<Notify>,
    done: Arc<Notify>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        match self.finished {
            true => self.done.notify_one(),
            false => self.gone.notify_one(),
        }
    }
}

impl AsyncRead for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.finished = true;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Main 本机的实例：按实例记录和本机启动器认来源、核对目标。
pub struct LocalOwners {
    pub store: Arc<Store>,
    pub launcher: Arc<dyn Launcher>,
}

impl LocalOwners {
    async fn running(&self, rid: &str) -> bool {
        self.launcher.state(rid).await == SandboxState::Running
    }
}

#[async_trait]
impl Owners for LocalOwners {
    async fn owner(&self, addr: Ipv4Addr) -> Option<(String, i64)> {
        let id = self.store.instance_by_address(&addr.to_string()).ok()??;
        let i = self.store.get_instance(&id).ok()?;
        if i.node_id != LOCAL
            || !i.enabled
            || i.archived
            || i.epoch <= 0
            || i.runtime_applied.network != Network::Lan
        {
            return None;
        }
        let rid = i.runtime_id?;
        if rpc::runtime_epoch(&i.id, &rid) != Some(i.epoch) || !self.running(&rid).await {
            return None;
        }
        Some((i.id, i.epoch))
    }

    async fn verify(&self, instance: &str, epoch: i64, addr: Ipv4Addr) -> Result<(), String> {
        let i = self
            .store
            .get_instance(instance)
            .map_err(|_| "实例不存在".to_string())?;
        if i.node_id != LOCAL || i.epoch != epoch || i.address.as_deref() != Some(&addr.to_string())
        {
            return Err("实例、代次或地址不符".into());
        }
        let rid = format!("aos-{instance}-e{epoch}");
        if !self.running(&rid).await {
            return Err("实例没有运行".into());
        }
        Ok(())
    }
}

/// Main 本机来源：在进程内对接（20）。
pub struct LocalDialer {
    pub relay: Weak<Relay>,
}

#[async_trait]
impl crate::relay::Dialer for LocalDialer {
    async fn dial(&self, instance: &str, epoch: i64, dst: SocketAddrV4) -> Result<Link, String> {
        let r = self.relay.upgrade().ok_or("服务正在停止")?;
        r.dial(LOCAL, instance, epoch, dst).await
    }
}
