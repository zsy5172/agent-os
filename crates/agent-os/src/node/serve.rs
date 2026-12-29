//! 节点端执行 Main 的请求（18、19 第 3 批）。所有请求都按不可信处理：校验 ID、
//! 实例绑定和参数，路径由节点从本机目录拼出。见 docs/implementation/nodes.md 的“节点的校验”。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::mux::Stream;
use super::procstream;
use super::rpc::{self, ErrorBody, Reply, Req, WsAction};
use crate::memory::{MemoryError, MemoryFile, Precondition, Workspace, WsOps};
use crate::store::RuntimeSettings;
use crate::supervisor::launcher::{Launcher, SandboxState};
use crate::supervisor::{DriverError, StartRequest};

/// 节点上一个实例的绑定。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Bound {
    pub workspace_id: String,
    pub max_epoch: i64,
    /// 最近一次启动请求带的固定地址（20，第 5 批：截获时认来源，连接时核对目标）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<std::net::Ipv4Addr>,
    /// 最近一次启动请求的运行方式（25），离线备份和恢复用来核对系统的格式。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<crate::store::Isolation>,
}

pub(crate) fn load_bindings(dir: &Path) -> anyhow::Result<BTreeMap<String, Bound>> {
    match std::fs::read(dir.join("node/instances.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

pub struct Executor {
    pub data_dir: PathBuf,
    pub base_systems: Vec<String>,
    pub images_dir: PathBuf,
    pub launcher: Arc<dyn Launcher>,
    /// `[hardware]` 和是否用模拟的硬件目录（24）。
    hardware: (crate::hardware::HardwareConfig, bool),
    /// 硬件流的本机一端（24）。
    hw: crate::hardware::link::Endpoint,
    /// 本机硬件流的停止信号，按硬件键记（`hw_stop`）。
    hw_stops: Mutex<BTreeMap<String, Arc<tokio::sync::Notify>>>,
    bound: Mutex<BTreeMap<String, Bound>>,
    locks: crate::memory::Locks,
}

fn invalid(m: &str) -> Reply {
    Reply::invalid(m)
}

fn ok(v: Value) -> Reply {
    Reply::Ok(v)
}

impl Executor {
    pub fn new(
        rt: &crate::config::RuntimeConfig,
        launcher: Arc<dyn Launcher>,
    ) -> anyhow::Result<Arc<Self>> {
        let me = Self {
            data_dir: rt.data_dir.clone(),
            base_systems: rt.base_systems.clone(),
            images_dir: rt.images_dir.clone(),
            hardware: (rt.hardware.clone(), rt.driver == crate::config::Driver::Sim),
            hw: crate::hardware::link::endpoint(rt, Some(launcher.clone())),
            hw_stops: Mutex::new(BTreeMap::new()),
            launcher,
            bound: Mutex::new(load_bindings(&rt.data_dir)?),
            locks: Default::default(),
        };
        Ok(Arc::new(me))
    }

    fn bound_path(&self) -> PathBuf {
        self.data_dir.join("node").join("instances.json")
    }

    fn save(&self, m: &BTreeMap<String, Bound>) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(m).map_err(|e| e.to_string())?;
        super::identity::write_private_file(&self.bound_path(), &data).map_err(|e| format!("{e:#}"))
    }

    fn workspace_path(&self, ws: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(ws)
    }

    pub fn bindings(&self) -> BTreeMap<String, Bound> {
        self.bound.lock().unwrap().clone()
    }

    /// 核对或建立实例与工作区的绑定。`epoch` 给出时不能小于已记录的最大代次，并记下。
    fn bind(&self, instance: &str, ws: &str, epoch: Option<i64>) -> Result<bool, String> {
        let mut g = self.bound.lock().unwrap();
        let fresh = match g.get(instance) {
            Some(b) if b.workspace_id != ws => {
                return Err("实例已绑定到另一个工作区".into());
            }
            Some(b) => {
                if let Some(e) = epoch
                    && e < b.max_epoch
                {
                    return Err(format!("代次 {e} 早于节点上已用过的代次 {}", b.max_epoch));
                }
                false
            }
            None => true,
        };
        if fresh {
            // 第一次绑定时建立工作区；之后缺失的工作区不重建（18）。
            mkdir_private(&self.workspace_path(ws)).map_err(|e| format!("无法创建工作区：{e}"))?;
        }
        let mut next = g.clone();
        let entry = next.entry(instance.to_string()).or_insert(Bound {
            workspace_id: ws.to_string(),
            max_epoch: 0,
            address: None,
            isolation: None,
        });
        if let Some(e) = epoch {
            entry.max_epoch = entry.max_epoch.max(e);
        }
        if next != *g {
            self.save(&next)?;
            *g = next;
        }
        Ok(fresh)
    }

    /// 记下实例的固定地址和运行方式（启动请求成功校验后）。
    fn set_launch(
        &self,
        instance: &str,
        address: Option<std::net::Ipv4Addr>,
        isolation: crate::store::Isolation,
    ) -> Result<(), String> {
        let mut g = self.bound.lock().unwrap();
        let Some(b) = g.get(instance) else {
            return Err("节点上没有这个实例".into());
        };
        if b.address == address && b.isolation == Some(isolation) {
            return Ok(());
        }
        let mut next = g.clone();
        if let Some(b) = next.get_mut(instance) {
            b.address = address;
            b.isolation = Some(isolation);
        }
        self.save(&next)?;
        *g = next;
        Ok(())
    }

    fn mesh(&self) -> Arc<crate::relay::Mesh> {
        crate::relay::Mesh::for_dir(&self.data_dir)
    }

    /// 关闭以这个实例地址为一端的跨节点连接（停止、换代、销毁时）。
    fn close_flows(&self, instance: &str) {
        if let Some(a) = self
            .bound
            .lock()
            .unwrap()
            .get(instance)
            .and_then(|b| b.address)
        {
            self.mesh().close_address(a);
        }
    }

    fn check_bound(&self, instance: &str) -> Result<Bound, String> {
        self.bound
            .lock()
            .unwrap()
            .get(instance)
            .cloned()
            .ok_or_else(|| "节点上没有这个实例".into())
    }

    fn check_runtime(&self, r: &RuntimeSettings) -> Result<(), String> {
        if !self.base_systems.contains(&r.base_system)
            || crate::supervisor::rootfs::archive_path(&self.images_dir, &r.base_system).is_err()
        {
            return Err(format!("节点上没有基础系统 {}", r.base_system));
        }
        if !(r.cpu > 0.0 && r.cpu <= 256.0) || !r.cpu.is_finite() {
            return Err("CPU 超出范围".into());
        }
        if !(64..=1_048_576).contains(&r.memory_mb) || !(16..=65_536).contains(&r.pids) {
            return Err("内存或进程数超出范围".into());
        }
        Ok(())
    }

    /// 实例和沙箱 ID 一致且与绑定相符，返回代次。
    /// 硬件流的实例一端：沙箱属于实例、是本机记下的最新一代、正在运行（24）。
    async fn check_running(
        &self,
        instance: &str,
        expect: i64,
        runtime_id: &str,
    ) -> Result<(), String> {
        let epoch = self.check_sandbox(instance, runtime_id)?;
        if epoch != expect {
            return Err("代次不符".into());
        }
        let b = self.check_bound(instance)?;
        if b.max_epoch != epoch {
            return Err("不是本机记下的最新一代".into());
        }
        if self.launcher.state(runtime_id).await != SandboxState::Running {
            return Err("沙箱没有运行".into());
        }
        Ok(())
    }

    fn check_sandbox(&self, instance: &str, runtime_id: &str) -> Result<i64, String> {
        if !rpc::valid_id("inst-", instance) {
            return Err("实例 ID 无效".into());
        }
        let epoch = rpc::runtime_epoch(instance, runtime_id).ok_or("沙箱 ID 与实例不符")?;
        self.check_bound(instance)?;
        Ok(epoch)
    }

    /// 处理一个 Main 打开的流。
    pub async fn handle(self: Arc<Self>, mut s: Stream) {
        let req: Req =
            match tokio::time::timeout(Duration::from_secs(15), rpc::read_json(&mut s)).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let _ = rpc::write_json(&mut s, &invalid(&format!("请求无法解析：{e}"))).await;
                    return;
                }
                Err(_) => return,
            };
        let op = req.op();
        match req {
            Req::Bridge {
                instance,
                runtime_id,
            } => {
                if let Err(e) = self.check_sandbox(&instance, &runtime_id) {
                    let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                    return;
                }
                if self.launcher.state(&runtime_id).await != SandboxState::Running {
                    let _ = rpc::write_json(
                        &mut s,
                        &Reply::driver(DriverError::Unavailable("沙箱没有运行".into())),
                    )
                    .await;
                    return;
                }
                match self.launcher.bridge(&instance, &runtime_id).await {
                    Ok(io) => {
                        if rpc::write_json(&mut s, &ok(Value::Null)).await.is_ok() {
                            procstream::serve(s, io.child, io.stdin, io.stdout, None).await;
                        }
                    }
                    Err(e) => {
                        let _ = rpc::write_json(&mut s, &Reply::driver(e)).await;
                    }
                }
            }
            Req::Exec {
                instance,
                runtime_id,
                purpose,
            } => {
                let argv = match self
                    .check_sandbox(&instance, &runtime_id)
                    .and_then(|_| purpose.argv())
                {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                        return;
                    }
                };
                if self.launcher.state(&runtime_id).await != SandboxState::Running {
                    let _ = rpc::write_json(
                        &mut s,
                        &Reply::driver(DriverError::Unavailable("沙箱没有运行".into())),
                    )
                    .await;
                    return;
                }
                match self.launcher.exec(&instance, &runtime_id, &argv).await {
                    Ok(io) => {
                        if rpc::write_json(&mut s, &ok(Value::Null)).await.is_ok() {
                            procstream::serve(s, io.child, io.stdin, io.stdout, Some(io.stderr))
                                .await;
                        }
                    }
                    Err(e) => {
                        let _ = rpc::write_json(&mut s, &Reply::driver(e)).await;
                    }
                }
            }
            Req::HwExport {
                key,
                name,
                params,
                remote,
                source,
                ..
            } => match match &source {
                Some(src) => self.hw.export_source(src, remote).await,
                None => self.hw.export(&key, remote, &name, &params).await,
            } {
                Ok(ex) => {
                    let device = serde_json::to_value(&ex.info).unwrap_or(Value::Null);
                    if rpc::write_json(&mut s, &ok(json!({"device": device})))
                        .await
                        .is_ok()
                    {
                        ex.run(s).await;
                    }
                }
                Err(e) => {
                    let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                }
            },
            Req::HwAttach {
                instance,
                epoch,
                runtime_id,
                name,
                device,
            } => {
                if let Err(e) = self.check_running(&instance, epoch, &runtime_id).await {
                    let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                    return;
                }
                match self.hw.attach(&instance, &runtime_id, &name, &device).await {
                    Ok(a) => {
                        if rpc::write_json(&mut s, &ok(Value::Null)).await.is_ok() {
                            a.run(s).await;
                        }
                    }
                    Err(e) => {
                        let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                    }
                }
            }
            Req::HwLocal {
                instance,
                epoch,
                runtime_id,
                name,
                key,
                params,
                source,
            } => {
                if let Err(e) = self.check_running(&instance, epoch, &runtime_id).await {
                    let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                    return;
                }
                match self
                    .hw
                    .local(
                        &instance,
                        &runtime_id,
                        &name,
                        &key,
                        &params,
                        source.as_ref(),
                    )
                    .await
                {
                    Ok(l) => {
                        if rpc::write_json(&mut s, &ok(Value::Null)).await.is_ok() {
                            let stop = Arc::new(tokio::sync::Notify::new());
                            self.hw_stops
                                .lock()
                                .unwrap()
                                .insert(key.clone(), stop.clone());
                            tokio::select! {
                                _ = l.run(s) => {}
                                _ = stop.notified() => {}
                            }
                            let mut g = self.hw_stops.lock().unwrap();
                            if g.get(&key).is_some_and(|n| Arc::ptr_eq(n, &stop)) {
                                g.remove(&key);
                            }
                        }
                    }
                    Err(e) => {
                        let _ = rpc::write_json(&mut s, &invalid(&e)).await;
                    }
                }
            }
            Req::Connect {
                instance,
                epoch,
                address,
                port,
            } => {
                if !rpc::valid_id("inst-", &instance) {
                    let _ = rpc::write_json(&mut s, &invalid("实例 ID 无效")).await;
                    return;
                }
                let mesh = self.mesh();
                let dst = std::net::SocketAddrV4::new(address, port);
                match mesh.connect(&instance, epoch, dst).await {
                    Ok((tcp, permit)) => {
                        if rpc::write_json(&mut s, &ok(Value::Null)).await.is_ok() {
                            mesh.pipe(address, tcp, crate::relay::Link::plain(Box::new(s)), permit)
                                .await;
                        }
                    }
                    Err(e) => {
                        let _ =
                            rpc::write_json(&mut s, &Reply::driver(DriverError::Unavailable(e)))
                                .await;
                    }
                }
            }
            other => {
                let reply = self.call(other).await;
                if let Reply::Error(e) = &reply {
                    tracing::warn!("Main 的 {op} 请求失败：{e:?}");
                }
                let _ = rpc::write_json(&mut s, &reply).await;
            }
        }
    }

    async fn call(&self, req: Req) -> Reply {
        match req {
            Req::Dial { .. }
            | Req::Connect { .. }
            | Req::HwExport { .. }
            | Req::HwAttach { .. }
            | Req::HwLocal { .. } => invalid("这个请求不能在这里处理"),
            Req::Launch {
                instance,
                epoch,
                runtime_id,
                workspace_id,
                runtime,
                reset_system,
                address,
            } => {
                let addr = match address.as_deref().map(str::parse::<std::net::Ipv4Addr>) {
                    None => None,
                    Some(Ok(a)) => Some(a),
                    Some(Err(_)) => return invalid("实例地址无效"),
                };
                if !rpc::valid_id("inst-", &instance) || !rpc::valid_id("ws-", &workspace_id) {
                    return invalid("实例或工作区 ID 无效");
                }
                if rpc::runtime_epoch(&instance, &runtime_id) != Some(epoch) {
                    return invalid("沙箱 ID 与实例或代次不符");
                }
                if let Err(e) = self.check_runtime(&runtime) {
                    return invalid(&e);
                }
                let ws = self.workspace_path(&workspace_id);
                if let Err(e) = self.bind(&instance, &workspace_id, Some(epoch)) {
                    return invalid(&e);
                }
                // 新的一代：旧代的跨节点连接关闭。
                self.close_flows(&instance);
                if let Err(e) = self.set_launch(&instance, addr, runtime.isolation) {
                    return Reply::driver(DriverError::Failed(e));
                }
                // 缺失的工作区只在第一次绑定时创建，不把丢失的工作区当作空目录（18）。
                if !ws.exists() {
                    return Reply::driver(DriverError::Failed("工作区不存在".into()));
                }
                let req = StartRequest {
                    instance,
                    epoch,
                    runtime_id,
                    workspace_id,
                    workspace: ws,
                    address,
                    runtime,
                    reset_system,
                    patience: 1,
                };
                match self.launcher.launch(&req).await {
                    Ok(l) => ok(json!({"lan_address": l.lan_address, "tools": l.tools})),
                    Err(e) => Reply::driver(e),
                }
            }
            Req::State { runtime_id } => {
                let Some(inst) = crate::supervisor::nodes::instance_of(&runtime_id) else {
                    return invalid("沙箱 ID 无效");
                };
                if self.check_sandbox(inst, &runtime_id).is_err() {
                    // 节点上没有这个实例：沙箱也不会存在。
                    return ok(json!({"state": "missing"}));
                }
                let st = match self.launcher.state(&runtime_id).await {
                    SandboxState::Running => "running",
                    SandboxState::Stopped => "stopped",
                    SandboxState::Missing => "missing",
                    SandboxState::Unknown => "unknown",
                };
                ok(json!({"state": st}))
            }
            Req::Kill { runtime_id, force } => {
                let Some(inst) = crate::supervisor::nodes::instance_of(&runtime_id) else {
                    return invalid("沙箱 ID 无效");
                };
                let epoch = match self.check_sandbox(inst, &runtime_id) {
                    Ok(e) => e,
                    Err(e) => return invalid(&e),
                };
                if self.check_bound(inst).is_ok_and(|b| b.max_epoch == epoch) {
                    self.close_flows(inst);
                }
                match self.launcher.kill(&runtime_id, force).await {
                    Ok(()) => ok(Value::Null),
                    Err(e) => Reply::driver(e),
                }
            }
            Req::Destroy {
                instance,
                runtime_id,
            } => {
                let epoch = match self.check_sandbox(&instance, &runtime_id) {
                    Ok(e) => e,
                    Err(e) => return invalid(&e),
                };
                if self
                    .check_bound(&instance)
                    .is_ok_and(|b| b.max_epoch == epoch)
                {
                    self.close_flows(&instance);
                }
                self.launcher.destroy(&instance, &runtime_id).await;
                ok(Value::Null)
            }
            Req::Stats { runtime_id } => {
                let Some(inst) = crate::supervisor::nodes::instance_of(&runtime_id) else {
                    return invalid("沙箱 ID 无效");
                };
                if let Err(e) = self.check_sandbox(inst, &runtime_id) {
                    return invalid(&e);
                }
                ok(serde_json::to_value(self.launcher.stats(&runtime_id).await)
                    .unwrap_or(Value::Null))
            }
            Req::Adopt {
                instance,
                runtime_id,
            } => {
                let epoch = match self.check_sandbox(&instance, &runtime_id) {
                    Ok(e) => e,
                    Err(e) => return invalid(&e),
                };
                let _ = epoch;
                match self.launcher.adopt(&instance, &runtime_id).await {
                    Some(l) => ok(json!({"lan_address": l.lan_address, "tools": l.tools})),
                    None => ok(Value::Null),
                }
            }
            Req::Workspace {
                instance,
                workspace_id,
                action,
            } => self.workspace(instance, workspace_id, action).await,
            Req::HardwareCheck {
                key,
                kind,
                controller,
                line,
                address,
            } => {
                let (cfg, sim) = self.hardware.clone();
                match tokio::task::spawn_blocking(move || match controller {
                    Some(c) => crate::hardware::check_added(
                        &cfg,
                        sim,
                        kind,
                        &c,
                        line.or(address).unwrap_or(u32::MAX),
                    ),
                    None => crate::hardware::check(&cfg, sim, &key, kind),
                })
                .await
                {
                    Ok(Ok(c)) => ok(serde_json::to_value(c).unwrap_or(Value::Null)),
                    Ok(Err(reason)) => ok(json!({"refused": reason})),
                    Err(e) => Reply::Error(ErrorBody::Failed {
                        message: e.to_string(),
                    }),
                }
            }
            Req::HwStop { key } => {
                if let Some(n) = self.hw_stops.lock().unwrap().remove(&key) {
                    n.notify_waiters();
                }
                crate::hardware::emul::stop(&key);
                ok(Value::Null)
            }
            Req::HwActivity { key } => ok(crate::hardware::emul::activity(&key)),
            Req::Machine {} => {
                ok(serde_json::to_value(crate::machine::read(&self.data_dir))
                    .unwrap_or(Value::Null))
            }
            Req::UsbipList { host, port } => {
                if !crate::hardware::source::valid_address(&host, port) {
                    return invalid("来源的地址或端口无效");
                }
                self.usbip_query(move || crate::hardware::source::list(&host, port))
                    .await
            }
            Req::UsbipProbe { source } => {
                if !source.valid() {
                    return invalid("来源的地址或总线号无效");
                }
                self.usbip_query(move || crate::hardware::source::probe(&source))
                    .await
            }
            Req::HwEject {
                instance,
                epoch,
                runtime_id,
                name,
                release,
            } => {
                let r = if release {
                    self.hw.release(&instance, &runtime_id, &name).await
                } else if let Err(e) = self.check_running(&instance, epoch, &runtime_id).await {
                    Err(e)
                } else {
                    self.hw.eject(&instance, &runtime_id, &name).await
                };
                match r {
                    Ok(()) => ok(Value::Null),
                    Err(e) => invalid(&e),
                }
            }
            Req::Bridge { .. } | Req::Exec { .. } => invalid("流的用途不对"),
        }
    }

    async fn usbip_query<T: Serialize + Send + 'static>(
        &self,
        query: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> Reply {
        let cfg = &self.hardware.0;
        if !cfg.allows(crate::hardware::Kind::Usb) || !cfg.allow_usbip {
            return ok(
                json!({"refused": "节点未开放 USB/IP 来源", "code": "hardware_usbip_closed"}),
            );
        }
        match tokio::task::spawn_blocking(query).await {
            Ok(Ok(r)) => ok(serde_json::to_value(r).unwrap_or(Value::Null)),
            Ok(Err(e)) => ok(json!({"refused": e.to_string()})),
            Err(e) => invalid(&e.to_string()),
        }
    }

    async fn workspace(&self, instance: String, ws: String, action: WsAction) -> Reply {
        if !rpc::valid_id("inst-", &instance) || !rpc::valid_id("ws-", &ws) {
            return invalid("实例或工作区 ID 无效");
        }
        if let Err(e) = self.bind(&instance, &ws, None) {
            return invalid(&e);
        }
        let path = self.workspace_path(&ws);
        if !path.exists() {
            return Reply::Error(ErrorBody::Memory {
                error: MemoryError::Unavailable("节点上的工作区不存在".into()).into(),
            });
        }
        if matches!(action, WsAction::Usage) {
            // 只读统计，不等记忆写入锁和备份锁。
            let res = tokio::task::spawn_blocking(move || {
                Workspace::open(&path).and_then(|w| WsOps::usage(&w))
            })
            .await;
            return match res {
                Ok(Ok(u)) => ok(serde_json::to_value(u).unwrap_or_default()),
                Ok(Err(e)) => Reply::Error(ErrorBody::Memory { error: e.into() }),
                Err(e) => Reply::driver(DriverError::Failed(e.to_string())),
            };
        }
        let dir = self.data_dir.join("instances").join(&instance);
        let lock = self.locks.get(&instance);
        let res = tokio::task::spawn_blocking(move || -> Result<Value, MemoryError> {
            let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ops = crate::backup::lock_instance(&dir)
                .map_err(|e| MemoryError::Unavailable(e.to_string()))?;
            let w = Workspace::open(&path)?;
            let file = |f: &str| MemoryFile::parse(f).ok_or(MemoryError::NotFound);
            Ok(match action {
                WsAction::Create => Value::Null,
                WsAction::List => serde_json::to_value(WsOps::list(&w)?).unwrap_or_default(),
                WsAction::Read { file: f } => {
                    serde_json::to_value(WsOps::read(&w, &file(&f)?)?).unwrap_or_default()
                }
                WsAction::Write {
                    file: f,
                    content,
                    if_match,
                } => {
                    let pre = match &if_match {
                        Some(v) => Precondition::IfMatch(v),
                        None => Precondition::IfNoneMatch,
                    };
                    serde_json::to_value(WsOps::write(&w, &file(&f)?, &content, pre)?)
                        .unwrap_or_default()
                }
                WsAction::Delete { file: f, version } => {
                    WsOps::delete(&w, &file(&f)?, &version)?;
                    Value::Null
                }
                WsAction::Snapshot { auto_memory } => {
                    serde_json::to_value(WsOps::snapshot(&w, auto_memory)?).unwrap_or_default()
                }
                WsAction::InboxPut {
                    message_id,
                    name,
                    offset,
                    data,
                    last,
                } => {
                    use base64::Engine as _;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|e| MemoryError::Io(std::io::Error::other(e)))?;
                    if bytes.len() > 4 * 1024 * 1024 {
                        return Err(MemoryError::TooLarge);
                    }
                    serde_json::to_value(WsOps::inbox_put(
                        &w,
                        &message_id,
                        &name,
                        offset,
                        &bytes,
                        last,
                    )?)
                    .unwrap_or_default()
                }
                WsAction::Usage => serde_json::to_value(WsOps::usage(&w)?).unwrap_or_default(),
            })
        })
        .await;
        match res {
            Ok(Ok(v)) => ok(v),
            Ok(Err(e)) => Reply::Error(ErrorBody::Memory { error: e.into() }),
            Err(e) => Reply::driver(DriverError::Failed(e.to_string())),
        }
    }

    /// 上报给 Main 的实例：绑定和运行中的沙箱（第 3 批“节点上报的实例”）。
    pub async fn report(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for (inst, b) in self.bindings() {
            // 现场代次（14）：系统目录标识和实例目录里现存的 bundle。
            let dir = self.data_dir.join("instances").join(&inst);
            let on_disk = crate::supervisor::rootfs::on_disk_epoch(&dir);
            let mut epochs = std::collections::BTreeSet::from([b.max_epoch, on_disk]);
            epochs.extend(
                crate::supervisor::rootfs::bundles(&dir)
                    .iter()
                    .map(|(e, _)| *e),
            );
            let mut running = Vec::new();
            for e in epochs.into_iter().filter(|e| *e > 0) {
                let rid = format!("aos-{inst}-e{e}");
                if self.launcher.state(&rid).await == SandboxState::Running {
                    running.push(rid);
                }
            }
            out.push(json!({
                "instance": inst,
                "workspace_id": b.workspace_id,
                "max_epoch": b.max_epoch,
                "on_disk_epoch": on_disk,
                "running": running,
            }));
        }
        out
    }
}

#[async_trait::async_trait]
impl crate::relay::Owners for Executor {
    async fn owner(&self, addr: std::net::Ipv4Addr) -> Option<(String, i64)> {
        let hit = self
            .bound
            .lock()
            .unwrap()
            .iter()
            .find(|(_, b)| b.address == Some(addr) && b.max_epoch > 0)
            .map(|(i, b)| (i.clone(), b.max_epoch));
        let (inst, epoch) = hit?;
        let rid = format!("aos-{inst}-e{epoch}");
        (self.launcher.state(&rid).await == SandboxState::Running).then_some((inst, epoch))
    }

    async fn verify(
        &self,
        instance: &str,
        epoch: i64,
        addr: std::net::Ipv4Addr,
    ) -> Result<(), String> {
        let b = self.check_bound(instance)?;
        if b.max_epoch != epoch {
            return Err(format!("代次 {epoch} 不是节点上的当前代次"));
        }
        if b.address != Some(addr) {
            return Err("地址与实例不符".into());
        }
        let rid = format!("aos-{instance}-e{epoch}");
        if self.launcher.state(&rid).await != SandboxState::Running {
            return Err("实例没有运行".into());
        }
        Ok(())
    }
}

fn mkdir_private(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}
