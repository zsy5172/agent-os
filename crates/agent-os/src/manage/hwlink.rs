//! 硬件的接通器（24，hardware.md 的“接通与断开”）：按授权、实例和节点的状态接通或断开
//! 硬件流。每 5 秒核对一次，授权和收回时立即核对。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::task::JoinHandle;

use crate::hardware::host::DeviceInfo;
use crate::hardware::link::{Endpoint, Target};
use crate::node::hub::NodeHub;
use crate::node::mux::Stream;
use crate::node::rpc::{self, Reply, Req};
use crate::store::{HardwareRow, Instance, Isolation, Store};
use crate::supervisor::nodes::LOCAL;

/// 核对的间隔。
const EVERY: Duration = Duration::from_secs(5);
/// 一条流断开后，同一硬件再次接通前的等待。
const BACKOFF: Duration = Duration::from_secs(10);
/// 等节点答复的时间。
const REPLY: Duration = Duration::from_secs(30);

struct Link {
    /// 实例和沙箱：换代后要重新接通。
    sig: String,
    task: JoinHandle<()>,
    /// GPIO：断开时让硬件所在节点立即置安全值（节点、硬件 ID）。
    stop: Option<(String, String)>,
}

pub struct HwLinks {
    store: Arc<Store>,
    hub: Weak<NodeHub>,
    local: Option<Endpoint>,
    local_enabled: bool,
    links: Mutex<HashMap<String, Link>>,
    ended: Arc<Mutex<HashMap<String, Instant>>>,
    /// 已弹出的 U 盘：硬件 ID 对应实例和沙箱，换代后失效（第 4 批）。
    ejected: Mutex<HashMap<String, String>>,
    kick: tokio::sync::Notify,
}

async fn open(hub: &Weak<NodeHub>, node: &str, req: &Req) -> Result<(Stream, Value), String> {
    let mux = hub
        .upgrade()
        .and_then(|h| h.mux(node))
        .ok_or_else(|| format!("节点 {node} 未连接"))?;
    let mut s = mux.open().await.map_err(|e| e.to_string())?;
    rpc::write_json(&mut s, req)
        .await
        .map_err(|e| e.to_string())?;
    let reply: Reply = tokio::time::timeout(REPLY, rpc::read_json(&mut s))
        .await
        .map_err(|_| "等待节点答复超时".to_string())?
        .map_err(|e| e.to_string())?;
    match reply {
        Reply::Ok(v) => Ok((s, v)),
        Reply::Error(e) => Err(e.into_driver().to_string()),
    }
}

/// 读到结尾为止：用来保持一条控制流。
async fn hold<S: tokio::io::AsyncRead + Unpin>(mut s: S) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 64];
    while let Ok(n) = s.read(&mut buf).await {
        if n == 0 {
            break;
        }
    }
}

impl HwLinks {
    pub fn new(
        store: Arc<Store>,
        hub: Weak<NodeHub>,
        local: Option<Endpoint>,
        local_enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            local,
            local_enabled,
            links: Mutex::new(HashMap::new()),
            ended: Arc::new(Mutex::new(HashMap::new())),
            ejected: Mutex::new(HashMap::new()),
            kick: tokio::sync::Notify::new(),
        })
    }

    /// 启动核对循环。
    pub fn spawn(
        self: &Arc<Self>,
        catalog: impl Fn(&str) -> Option<crate::hardware::Catalog> + Send + Sync + 'static,
    ) {
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(m) = me.upgrade() else {
                    return;
                };
                m.reconcile(&catalog);
                let wait = tokio::time::sleep(EVERY);
                tokio::select! {
                    _ = wait => {}
                    _ = m.kick.notified() => {}
                }
            }
        });
    }

    /// 立即核对一次（授权、收回之后）。
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    /// 当前接通的硬件 ID（测试和页面用）。
    pub fn active(&self) -> Vec<String> {
        let mut g = self.links.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|_, l| !l.task.is_finished());
        let mut v: Vec<String> = g
            .keys()
            .filter(|k| !k.starts_with("stop:"))
            .cloned()
            .collect();
        v.sort();
        v
    }

    /// 本机节点的一端（Main 进程里直接调用）。
    pub fn local_endpoint(&self) -> Option<&Endpoint> {
        self.local.as_ref()
    }

    /// 记下弹出：这一代不再接通。
    pub fn mark_ejected(&self, hw: &str, sig: String) {
        self.ejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hw.to_string(), sig);
        self.kick();
    }

    /// 授权或收回后清掉弹出的记录。
    pub fn clear_ejected(&self, hw: &str) {
        self.ejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(hw);
    }

    pub fn is_ejected(&self, hw: &str) -> bool {
        self.ejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(hw)
    }

    fn online(&self, node: &str) -> bool {
        if node == LOCAL {
            return self.local_enabled && self.local.is_some();
        }
        self.hub.upgrade().is_some_and(|h| h.is_online(node))
    }

    fn desired(
        &self,
        catalog: &dyn Fn(&str) -> Option<crate::hardware::Catalog>,
    ) -> HashMap<String, (HardwareRow, Instance, String)> {
        let mut out = HashMap::new();
        let Ok(rows) = self.store.list_hardware() else {
            return out;
        };
        for h in rows {
            let Some(g) = &h.grant else {
                continue;
            };
            if g.revoke_pending {
                continue;
            }
            let Ok(inst) = self.store.get_instance(&g.instance_id) else {
                continue;
            };
            let Some(rid) = inst.runtime_id.clone() else {
                continue;
            };
            if inst.archived
                || !inst.is_running()
                || inst.runtime_applied.isolation == Isolation::Gvisor
                || !self.online(&h.node_id)
                || !self.online(&inst.node_id)
            {
                continue;
            }
            // 跨节点时硬件所在节点要允许其他节点上的实例使用。
            let Some(cat) = catalog(&h.node_id) else {
                continue;
            };
            // GPIO 引脚和 I²C 地址不在识别结果里，由 A 在导出时核对。
            let listed = matches!(h.kind.as_str(), "gpio" | "i2c")
                || cat.devices.iter().any(|d| d.id == h.hw_key)
                || self.store.get_usbip_source(&h.hw_key).is_ok();
            if !listed || (h.node_id != inst.node_id && !cat.allow_remote) {
                continue;
            }
            // 弹出过的 U 盘：同一代不再接通，换代后清掉记录。
            let sig = format!("{}:{rid}", inst.id);
            {
                let mut ej = self.ejected.lock().unwrap_or_else(|e| e.into_inner());
                match ej.get(&h.id) {
                    Some(s) if *s == sig => continue,
                    Some(_) => {
                        ej.remove(&h.id);
                    }
                    None => {}
                }
            }
            out.insert(h.id.clone(), (h, inst, rid));
        }
        out
    }

    /// 离线时收回的授权：节点重连后先让节点断开，确认后删除授权行。
    fn finish_pending(self: &Arc<Self>) {
        let Ok(rows) = self.store.list_hardware() else {
            return;
        };
        for h in rows {
            if !h.grant.as_ref().is_some_and(|g| g.revoke_pending) {
                continue;
            }
            if h.node_id == LOCAL {
                let _ = self.store.finish_revoke(&h.id);
                continue;
            }
            if !self.online(&h.node_id) {
                continue;
            }
            let key = format!("stop:{}", h.id);
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            if links.get(&key).is_some_and(|l| !l.task.is_finished()) {
                continue;
            }
            let me = self.clone();
            let task = tokio::spawn(async move {
                match open(
                    &me.hub,
                    &h.node_id,
                    &Req::HwStop {
                        key: h.hw_key.clone(),
                    },
                )
                .await
                {
                    Ok(_) => {
                        let _ = me.store.finish_revoke(&h.id);
                    }
                    Err(e) => tracing::warn!(hardware = %h.name, "收回时节点没有确认断开：{e}"),
                }
            });
            links.insert(
                key.clone(),
                Link {
                    sig: key,
                    task,
                    stop: None,
                },
            );
        }
    }

    fn reconcile(self: &Arc<Self>, catalog: &dyn Fn(&str) -> Option<crate::hardware::Catalog>) {
        self.finish_pending();
        let want = self.desired(catalog);
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        links.retain(|id, l| {
            if id.starts_with("stop:") {
                return !l.task.is_finished();
            }
            let keep = !l.task.is_finished()
                && want
                    .get(id)
                    .is_some_and(|(_, i, rid)| l.sig == format!("{}:{rid}", i.id));
            if !keep {
                l.task.abort();
                if let Some((node, key)) = l.stop.take() {
                    self.send_stop(node, key);
                }
            }
            keep
        });
        let now = Instant::now();
        for (id, (h, inst, rid)) in want {
            if links.contains_key(&id) {
                continue;
            }
            if self
                .ended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .is_some_and(|t| now.duration_since(*t) < BACKOFF)
            {
                continue;
            }
            let sig = format!("{}:{rid}", inst.id);
            let stop = (h.kind == "gpio").then(|| (h.node_id.clone(), h.hw_key.clone()));
            let me = self.clone();
            let ended = self.ended.clone();
            let hid = id.clone();
            let task = tokio::spawn(async move {
                if let Err(e) = me.run(&h, &inst, &rid).await {
                    tracing::warn!(hardware = %h.name, "硬件流断开：{e}");
                }
                ended
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(hid, Instant::now());
            });
            links.insert(id, Link { sig, task, stop });
        }
    }

    /// 收回或实例停止：GPIO 输出立即置为安全值（hardware.md 的“安全值”）。
    fn send_stop(self: &Arc<Self>, node: String, key: String) {
        if node == LOCAL {
            crate::hardware::emul::stop(&key);
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = open(&me.hub, &node, &Req::HwStop { key }).await {
                tracing::warn!("GPIO 置安全值的请求没有送到节点 {node}：{e}");
            }
        });
    }

    /// 一条硬件流：准备两端，搬运到任一端关闭。
    async fn run(&self, h: &HardwareRow, inst: &Instance, rid: &str) -> Result<(), String> {
        // USB/IP 来源（第 5 批）。
        let source = self
            .store
            .get_usbip_source(&h.hw_key)
            .ok()
            .filter(|s| s.node_id == h.node_id)
            .map(|s| crate::hardware::source::Registered {
                source: crate::hardware::source::Source {
                    host: s.host,
                    port: s.port,
                    busid: s.busid,
                },
                vendor: s.vendor,
                product: s.product,
            });
        let allow_net = h.params["allow_net"].as_bool().unwrap_or(false);
        let target = if inst.runtime_applied.isolation == Isolation::Kvm {
            Target::Vm
        } else {
            Target::Container
        };
        if h.node_id == inst.node_id {
            if h.node_id == LOCAL {
                let ep = self.local.as_ref().ok_or("本机执行已关闭")?;
                let l = ep
                    .local(
                        &inst.id,
                        rid,
                        &h.name,
                        &h.hw_key,
                        &h.params,
                        source.as_ref(),
                    )
                    .await?;
                let (ctl, _keep) = tokio::io::duplex(64);
                l.run(ctl).await;
                return Ok(());
            }
            let (s, _) = open(
                &self.hub,
                &h.node_id,
                &Req::HwLocal {
                    instance: inst.id.clone(),
                    epoch: inst.epoch,
                    runtime_id: rid.to_string(),
                    name: h.name.clone(),
                    key: h.hw_key.clone(),
                    params: h.params.clone(),
                    source: source.clone(),
                },
            )
            .await?;
            hold(s).await;
            return Ok(());
        }
        // 跨节点：先导出，再挂入。
        let remote_a = h.node_id != LOCAL;
        let (export_stream, local_export, info) = if remote_a {
            let (s, v) = open(
                &self.hub,
                &h.node_id,
                &Req::HwExport {
                    hardware: h.id.clone(),
                    key: h.hw_key.clone(),
                    instance: inst.id.clone(),
                    epoch: inst.epoch,
                    target,
                    name: h.name.clone(),
                    params: h.params.clone(),
                    remote: true,
                    source: source.clone(),
                },
            )
            .await?;
            let info: DeviceInfo =
                serde_json::from_value(v["device"].clone()).map_err(|e| e.to_string())?;
            (Some(s), None, info)
        } else {
            let ep = self.local.as_ref().ok_or("本机执行已关闭")?;
            let ex = match &source {
                Some(src) => ep.export_source(src, true).await?,
                None => ep.export(&h.hw_key, true, &h.name, &h.params).await?,
            };
            let info = ex.info.clone();
            (None, Some(ex), info)
        };
        if inst.node_id == LOCAL {
            let ep = self.local.as_ref().ok_or("本机执行已关闭")?;
            let att = ep.attach(&inst.id, rid, &h.name, &info).await?;
            if let Some(s) = export_stream {
                att.run(s).await;
            }
            return Ok(());
        }
        let (attach_stream, _) = open(
            &self.hub,
            &inst.node_id,
            &Req::HwAttach {
                instance: inst.id.clone(),
                epoch: inst.epoch,
                runtime_id: rid.to_string(),
                name: h.name.clone(),
                device: info,
            },
        )
        .await?;
        match (export_stream, local_export) {
            (Some(mut a), _) => {
                let mut b = attach_stream;
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            }
            (None, Some(ex)) => ex.run(attach_stream, target, allow_net).await,
            (None, None) => {}
        }
        Ok(())
    }
}
