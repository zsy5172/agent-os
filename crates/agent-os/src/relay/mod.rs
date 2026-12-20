//! 跨节点 TCP 的截获端（20，第 5 批）：受管子网表、宿主规则、截获端口、来源核对、
//! 目标连接和本机的流登记。Node 和运行本机实例的 Main 各有一份，按数据目录取同一个对象。
//! 见 docs/implementation/nodes.md 的“跨节点 TCP”。

pub mod rules;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ipnet::{IpNet, Ipv4Net};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

/// 对接和连接的期限（自定）。
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// 每个节点会话最多同时转发的连接（自定，见文档）。
pub const MAX_FLOWS: usize = 192;

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
pub type Io = Box<dyn Duplex>;

/// 一条对接好的连接：字节流、关闭信号和登记（丢弃时撤销登记、归还名额）。
pub struct Link {
    pub io: Io,
    pub cancel: Arc<Notify>,
    pub guard: Box<dyn Send + Sync>,
}

impl Link {
    pub fn plain(io: Io) -> Self {
        Self {
            io,
            cancel: Arc::new(Notify::new()),
            guard: Box::new(()),
        }
    }
}

/// 受管子网表的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Managed {
    pub node: String,
    pub subnet: IpNet,
}

/// 表的修订号：规范 JSON 的 SHA-256 前 16 个十六进制字符。
pub fn revision(list: &[Managed]) -> String {
    let mut v = list.to_vec();
    v.sort_by(|a, b| (a.subnet, &a.node).cmp(&(b.subnet, &b.node)));
    let h = Sha256::digest(serde_json::to_vec(&v).unwrap_or_default());
    hex::encode(&h[..8])
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub subnet: IpNet,
    pub reason: String,
}

/// 本机记下的表（`<data_dir>/network/relay.json`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub revision: String,
    /// 本机以外的受管子网。
    pub remote: Vec<Managed>,
    #[serde(default)]
    pub conflicts: Vec<Conflict>,
}

impl Table {
    /// 截获的子网：远端受管子网里不冲突的。
    pub fn intercept(&self) -> Vec<IpNet> {
        self.remote
            .iter()
            .map(|m| m.subnet)
            .filter(|s| !self.conflicts.iter().any(|c| c.subnet == *s))
            .collect()
    }

    pub fn blocked(&self) -> Vec<IpNet> {
        self.remote.iter().map(|m| m.subnet).collect()
    }
}

/// 本机的实例：截获时认来源，连接时核对目标。
#[async_trait]
pub trait Owners: Send + Sync {
    /// 地址属于本机一个正在运行的联网实例时，返回实例和代次。
    async fn owner(&self, addr: Ipv4Addr) -> Option<(String, i64)>;
    /// 实例在这一代运行，固定地址就是 `addr`。
    async fn verify(&self, instance: &str, epoch: i64, addr: Ipv4Addr) -> Result<(), String>;
}

/// 把截获的连接交给 Main 对接。
#[async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, instance: &str, epoch: i64, dst: SocketAddrV4) -> Result<Link, String>;
}

/// 截获端在本机的网桥（`Network` 建立宿主边界后登记）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Host {
    bridge: String,
    subnet: IpNet,
    gateway: Ipv4Addr,
    deny_cidrs: Vec<Ipv4Net>,
}

struct Flow {
    addr: Ipv4Addr,
    cancel: Arc<Notify>,
}

pub struct Mesh {
    path: PathBuf,
    port: AtomicU16,
    table: Mutex<Table>,
    host: Mutex<Option<Host>>,
    problem: Mutex<Option<String>>,
    listening: Mutex<Option<(SocketAddrV4, tokio::task::JoinHandle<()>)>>,
    /// 已应用的截获子网（撤掉截获时先换 nat）。
    applied: tokio::sync::Mutex<Vec<IpNet>>,
    owners: RwLock<Option<Arc<dyn Owners>>>,
    dialer: RwLock<Option<Arc<dyn Dialer>>>,
    /// 测试用：固定地址到本机可达地址的替换（没有真实网桥时）。
    redirect: RwLock<HashMap<SocketAddrV4, SocketAddr>>,
    flows: Mutex<HashMap<u64, Flow>>,
    next: AtomicU64,
    limit: Arc<Semaphore>,
}

static MESHES: LazyLock<Mutex<HashMap<PathBuf, Arc<Mesh>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn reset(tcp: TcpStream) {
    let _ = socket2::SockRef::from(&tcp).set_linger(Some(Duration::ZERO));
    drop(tcp);
}

/// 在一对字节流之间搬运，任一关闭信号到达时中止。返回是否正常结束。
pub async fn splice<A, B>(a: &mut A, b: &mut B, cancels: &[&Notify]) -> bool
where
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let stop = async {
        match cancels {
            [] => std::future::pending::<()>().await,
            [x] => x.notified().await,
            [x, y, ..] => tokio::select! { _ = x.notified() => {}, _ = y.notified() => {} },
        }
    };
    tokio::select! {
        r = tokio::io::copy_bidirectional(a, b) => r.is_ok(),
        _ = stop => false,
    }
}

/// 两个截获端之间的字节流分帧：4 字节大端长度加数据，长度 0 表示正常关闭写方向。
/// 没有收到长度 0 就结束的流算异常中断，实例的连接被重置（自定：yamux 连接断开时流读到的
/// 也是结束，分不出正常关闭）。
pub const MAX_CHUNK: usize = 64 * 1024;

/// 在实例的 TCP 连接和分帧的流之间搬运。两个方向都正常结束时返回真。
pub async fn pump<T, I>(tcp: &mut T, io: &mut I, cancels: &[&Notify]) -> bool
where
    T: AsyncRead + AsyncWrite + Unpin + ?Sized,
    I: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut tr, mut tw) = tokio::io::split(tcp);
    let (mut ir, mut iw) = tokio::io::split(io);
    let up = async {
        let mut buf = vec![0u8; MAX_CHUNK];
        loop {
            let n = tr.read(&mut buf).await?;
            iw.write_all(&(n as u32).to_be_bytes()).await?;
            if n == 0 {
                iw.flush().await?;
                return iw.shutdown().await;
            }
            iw.write_all(&buf[..n]).await?;
        }
    };
    let down = async {
        let mut buf = vec![0u8; MAX_CHUNK];
        loop {
            let mut len = [0u8; 4];
            ir.read_exact(&mut len).await?;
            let n = u32::from_be_bytes(len) as usize;
            if n == 0 {
                return tw.shutdown().await;
            }
            if n > MAX_CHUNK {
                return Err(std::io::Error::other("分帧过长"));
            }
            ir.read_exact(&mut buf[..n]).await?;
            tw.write_all(&buf[..n]).await?;
        }
    };
    let both = async { tokio::try_join!(up, down).is_ok() };
    let stop = async {
        match cancels {
            [] => std::future::pending::<()>().await,
            [x] => x.notified().await,
            [x, y, ..] => tokio::select! { _ = x.notified() => {}, _ = y.notified() => {} },
        }
    };
    tokio::select! {
        ok = both => ok,
        _ = stop => false,
    }
}

impl Mesh {
    /// 数据目录对应的截获端（同一进程里同一目录只有一个）。
    pub fn for_dir(data_dir: &Path) -> Arc<Mesh> {
        let mut g = MESHES.lock().unwrap();
        g.entry(data_dir.to_path_buf())
            .or_insert_with(|| {
                let path = data_dir.join("network").join("relay.json");
                let table = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default();
                Arc::new(Mesh {
                    path,
                    port: AtomicU16::new(7790),
                    table: Mutex::new(table),
                    host: Mutex::new(None),
                    problem: Mutex::new(None),
                    listening: Mutex::new(None),
                    applied: tokio::sync::Mutex::new(Vec::new()),
                    owners: RwLock::new(None),
                    dialer: RwLock::new(None),
                    redirect: RwLock::new(HashMap::new()),
                    flows: Mutex::new(HashMap::new()),
                    next: AtomicU64::new(1),
                    limit: Arc::new(Semaphore::new(MAX_FLOWS)),
                })
            })
            .clone()
    }

    pub fn set_port(&self, port: u16) {
        self.port.store(port, Ordering::Relaxed);
    }

    pub fn set_owners(&self, o: Arc<dyn Owners>) {
        *self.owners.write().unwrap() = Some(o);
    }

    pub fn set_dialer(&self, d: Option<Arc<dyn Dialer>>) {
        *self.dialer.write().unwrap() = d;
    }

    /// 测试用：连接 `from` 时改连 `to`。
    pub fn redirect(&self, from: SocketAddrV4, to: SocketAddr) {
        self.redirect.write().unwrap().insert(from, to);
    }

    pub fn table(&self) -> Table {
        self.table.lock().unwrap().clone()
    }

    /// 上报的状态：修订号、截获的子网、冲突和问题。
    pub fn report(&self) -> Value {
        let t = self.table();
        json!({
            "revision": t.revision,
            "intercept": t.intercept().iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "conflicts": t.conflicts,
            "problem": self.problem.lock().unwrap().clone(),
        })
    }

    /// 换表。表或冲突变化时记下并重建规则。返回是否变化。
    pub async fn set_table(self: &Arc<Self>, t: Table) -> bool {
        {
            let mut g = self.table.lock().unwrap();
            if *g == t {
                return false;
            }
            *g = t.clone();
        }
        if let Ok(b) = serde_json::to_vec_pretty(&t)
            && let Err(e) = crate::node::identity::write_private_file(&self.path, &b)
        {
            tracing::warn!("保存受管子网表失败：{e:#}");
        }
        if let Err(e) = self.apply().await {
            tracing::warn!("跨节点转发规则：{e:#}");
        }
        true
    }

    /// `Network` 调用：登记网桥、启动巡检、建立宿主边界和截获规则。安装失败时报错，巡检仍会重试。
    pub async fn enable(
        self: &Arc<Self>,
        bridge: &str,
        subnet: IpNet,
        deny_cidrs: &[Ipv4Net],
    ) -> anyhow::Result<()> {
        let gateway = match crate::supervisor::network::gateway(&subnet) {
            Some(IpAddr::V4(g)) => g,
            _ => anyhow::bail!("网段 {subnet} 没有 IPv4 网关"),
        };
        let first = self
            .host
            .lock()
            .unwrap()
            .replace(Host {
                bridge: bridge.to_string(),
                subnet,
                gateway,
                deny_cidrs: deny_cidrs.to_vec(),
            })
            .is_none();
        if first {
            let mesh = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(crate::node::hub::HEARTBEAT).await;
                    if let Err(e) = mesh.repair_rules().await {
                        tracing::warn!("复查实例网络规则失败：{e:#}");
                    }
                }
            });
        }
        crate::supervisor::network::install_host_rules(&subnet, deny_cidrs).await?;
        self.apply().await
    }

    async fn repair_rules(self: &Arc<Self>) -> anyhow::Result<()> {
        use crate::supervisor::network::{install_host_rules, rules_present};
        let table = self.table();
        let host = self.host.lock().unwrap().as_ref().unwrap().clone();
        if rules_present(
            &host.subnet,
            &host.deny_cidrs,
            table.blocked().len(),
            table.intercept().len(),
        )
        .await?
            && self.problem.lock().unwrap().is_none()
        {
            return Ok(());
        }
        install_host_rules(&host.subnet, &host.deny_cidrs).await?;
        self.apply().await
    }

    /// 是否已在本机建立规则。
    pub fn enabled(&self) -> bool {
        self.host.lock().unwrap().is_some()
    }

    async fn apply(self: &Arc<Self>) -> anyhow::Result<()> {
        let Some(host) = self.host.lock().unwrap().clone() else {
            return Ok(());
        };
        let mut applied = self.applied.lock().await;
        let table = self.table();
        let port = self.port.load(Ordering::Relaxed);
        let mut intercept = table.intercept();
        let mut problem = None;
        if !intercept.is_empty()
            && let Err(e) = self.listen(SocketAddrV4::new(host.gateway, port))
        {
            problem = Some(format!("截获端口 {}:{port} 不能监听：{e}", host.gateway));
            intercept.clear();
        }
        let plan = rules::Plan {
            bridge: host.bridge.clone(),
            local: host.subnet,
            gateway: host.gateway,
            port,
            blocked: table.blocked(),
            intercept,
        };
        let r = rules::apply(&plan, &applied).await;
        match &r {
            Ok(()) => *applied = plan.intercept.clone(),
            Err(e) => problem = Some(format!("{e:#}")),
        }
        *self.problem.lock().unwrap() = problem;
        r
    }

    fn listen(self: &Arc<Self>, addr: SocketAddrV4) -> std::io::Result<()> {
        let mut g = self.listening.lock().unwrap();
        if g.as_ref()
            .is_some_and(|(a, t)| *a == addr && !t.is_finished())
        {
            return Ok(());
        }
        if let Some((_, t)) = g.take() {
            t.abort();
        }
        let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
        sock.set_reuse_address(true)?;
        sock.set_freebind_v4(true)?;
        sock.set_nonblocking(true)?;
        sock.bind(&SocketAddr::V4(addr).into())?;
        sock.listen(1024)?;
        let l = tokio::net::TcpListener::from_std(sock.into())?;
        let me = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let (tcp, peer) = match l.accept().await {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!("截获端口接受连接失败：{e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let dst = rustix::net::sockopt::ip_original_dst(&tcp);
                let me = me.clone();
                tokio::spawn(async move {
                    match dst {
                        Ok(dst) => me.intercepted(tcp, peer.ip(), dst).await,
                        Err(_) => reset(tcp),
                    }
                });
            }
        });
        *g = Some((addr, task));
        Ok(())
    }

    /// 处理一条截获的连接：核对来源和目标，交给 Main 对接后搬运。失败时重置。
    pub async fn intercepted(&self, tcp: TcpStream, src: IpAddr, dst: SocketAddrV4) {
        let IpAddr::V4(src) = src else {
            return reset(tcp);
        };
        if let Some(h) = self.host.lock().unwrap().as_ref()
            && !h.subnet.contains(&IpAddr::V4(src))
        {
            return reset(tcp);
        }
        if !self
            .table()
            .intercept()
            .iter()
            .any(|s| s.contains(&IpAddr::V4(*dst.ip())))
        {
            return reset(tcp);
        }
        let Ok(permit) = self.limit.clone().try_acquire_owned() else {
            tracing::warn!("跨节点连接超过 {MAX_FLOWS} 条，重置新连接");
            return reset(tcp);
        };
        let owners = self.owners.read().unwrap().clone();
        let Some((inst, epoch)) = (match owners {
            Some(o) => o.owner(src).await,
            None => None,
        }) else {
            return reset(tcp);
        };
        let dialer = self.dialer.read().unwrap().clone();
        let Some(d) = dialer else {
            return reset(tcp);
        };
        let link = match tokio::time::timeout(DIAL_TIMEOUT, d.dial(&inst, epoch, dst)).await {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => {
                tracing::debug!("{inst} → {dst} 未对接：{e}");
                return reset(tcp);
            }
            Err(_) => return reset(tcp),
        };
        self.pipe(src, tcp, link, permit).await;
    }

    /// 目标端：核对实例后从宿主连接 `dst`。
    pub async fn connect(
        &self,
        instance: &str,
        epoch: i64,
        dst: SocketAddrV4,
    ) -> Result<(TcpStream, OwnedSemaphorePermit), String> {
        if dst.port() == 0 {
            return Err("端口无效".into());
        }
        if let Some(h) = self.host.lock().unwrap().as_ref()
            && (!h.subnet.contains(&IpAddr::V4(*dst.ip())) || *dst.ip() == h.gateway)
        {
            return Err("地址不在本机实例网段里".into());
        }
        let owners = self.owners.read().unwrap().clone();
        match owners {
            Some(o) => o.verify(instance, epoch, *dst.ip()).await?,
            None => return Err("本机没有实例".into()),
        }
        let permit = self
            .limit
            .clone()
            .try_acquire_owned()
            .map_err(|_| "跨节点连接过多".to_string())?;
        let to = self
            .redirect
            .read()
            .unwrap()
            .get(&dst)
            .copied()
            .unwrap_or(SocketAddr::V4(dst));
        match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(to)).await {
            Ok(Ok(s)) => Ok((s, permit)),
            Ok(Err(e)) => Err(format!("连接 {dst} 失败：{e}")),
            Err(_) => Err(format!("连接 {dst} 超时")),
        }
    }

    /// 在实例的 TCP 连接和对接好的流之间搬运，按本机一端的地址登记。出错或被关闭时重置。
    pub async fn pipe(
        &self,
        local: Ipv4Addr,
        mut tcp: TcpStream,
        mut link: Link,
        _permit: OwnedSemaphorePermit,
    ) {
        let cancel = Arc::new(Notify::new());
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.flows.lock().unwrap().insert(
            id,
            Flow {
                addr: local,
                cancel: cancel.clone(),
            },
        );
        let ok = pump(&mut tcp, &mut link.io, &[&cancel, &link.cancel]).await;
        self.flows.lock().unwrap().remove(&id);
        if !ok {
            reset(tcp);
        }
    }

    /// 关闭以 `addr` 为本机一端的流（这一代的网络撤下时）。
    pub fn close_address(&self, addr: Ipv4Addr) {
        for f in self.flows.lock().unwrap().values() {
            if f.addr == addr {
                f.cancel.notify_one();
            }
        }
    }

    pub fn flow_count(&self) -> usize {
        self.flows.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn revision_follows_content_only() {
        let a = Managed {
            node: "local".into(),
            subnet: "10.90.1.0/24".parse().unwrap(),
        };
        let b = Managed {
            node: "node-x".into(),
            subnet: "10.90.2.0/24".parse().unwrap(),
        };
        assert_eq!(
            revision(&[a.clone(), b.clone()]),
            revision(&[b.clone(), a.clone()])
        );
        assert_ne!(revision(std::slice::from_ref(&a)), revision(&[a, b]));
        assert_eq!(revision(&[]).len(), 16);
    }

    #[test]
    fn conflicts_are_blocked_but_not_intercepted() {
        let t = Table {
            revision: "r".into(),
            remote: vec![
                Managed {
                    node: "a".into(),
                    subnet: "10.90.2.0/24".parse().unwrap(),
                },
                Managed {
                    node: "b".into(),
                    subnet: "10.90.3.0/24".parse().unwrap(),
                },
            ],
            conflicts: vec![Conflict {
                subnet: "10.90.3.0/24".parse().unwrap(),
                reason: "vpn".into(),
            }],
        };
        assert_eq!(
            t.intercept(),
            vec!["10.90.2.0/24".parse::<IpNet>().unwrap()]
        );
        assert_eq!(t.blocked().len(), 2);
    }

    /// yamux 一对流加 TCP：双向大数据、半关闭对应传递。
    #[tokio::test]
    async fn splice_carries_data_and_half_close() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (ma, _ia, _ta) = crate::node::mux::Mux::spawn(
            tokio_util::compat::TokioAsyncReadCompatExt::compat(a),
            crate::node::mux::Mode::Client,
        );
        let (_mb, mut ib, _tb) = crate::node::mux::Mux::spawn(
            tokio_util::compat::TokioAsyncReadCompatExt::compat(b),
            crate::node::mux::Mode::Server,
        );
        // 服务端：读到结束后回写长度再关闭。
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            s.write_all(&(buf.len() as u64).to_be_bytes())
                .await
                .unwrap();
            s.write_all(&buf).await.unwrap();
            s.shutdown().await.unwrap();
        });
        // 一端：yamux 流 ↔ 服务端 TCP。
        let side = tokio::spawn(async move {
            let mut st = ib.recv().await.unwrap();
            let mut tcp = TcpStream::connect(addr).await.unwrap();
            assert!(splice(&mut tcp, &mut st, &[]).await);
        });
        let mut st = ma.open().await.unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let w = data.clone();
        let (mut r, mut wr) = tokio::io::split(&mut st);
        let writer = async move {
            wr.write_all(&w).await.unwrap();
            wr.shutdown().await.unwrap();
        };
        let reader = async move {
            let mut out = Vec::new();
            r.read_to_end(&mut out).await.unwrap();
            out
        };
        let ((), out) = tokio::join!(writer, reader);
        assert_eq!(
            u64::from_be_bytes(out[..8].try_into().unwrap()),
            data.len() as u64
        );
        assert_eq!(&out[8..], &data[..]);
        server.await.unwrap();
        side.await.unwrap();
    }

    /// 分帧：正常结束两边都看到结束；分帧流没有结束标记就断开时搬运算失败（重置实例）。
    #[tokio::test]
    async fn pump_marks_clean_end_and_abort() {
        // 正常：两个截获端经一对内存管道相连。
        let (x, y) = tokio::io::duplex(1024);
        let (mut a1, mut a2) = tokio::io::duplex(1024);
        let (mut b1, mut b2) = tokio::io::duplex(1024);
        let p1 = tokio::spawn(async move {
            let mut x = x;
            pump(&mut a2, &mut x, &[]).await
        });
        let p2 = tokio::spawn(async move {
            let mut y = y;
            pump(&mut b2, &mut y, &[]).await
        });
        a1.write_all(b"hello").await.unwrap();
        a1.shutdown().await.unwrap();
        let mut got = Vec::new();
        b1.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"hello");
        b1.write_all(b"back").await.unwrap();
        b1.shutdown().await.unwrap();
        let mut got = Vec::new();
        a1.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"back");
        assert!(p1.await.unwrap() && p2.await.unwrap());

        // 异常：分帧流直接结束。
        let (x, y) = tokio::io::duplex(1024);
        let (_c1, mut c2) = tokio::io::duplex(1024);
        drop(y);
        let mut x = x;
        assert!(!pump(&mut c2, &mut x, &[]).await);
    }
}
