//! 按实例所属节点路由启动器调用（18）。`SandboxSupervisor` 只看到一个启动器，
//! 本路由器把每次调用交给实例所属节点的启动器：`local` 是本机的启动器，
//! 远端节点的启动器由节点会话注册。见 docs/implementation/nodes.md。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::store::Store;

use super::launcher::{BridgeIo, ExecIo, Launched, Launcher, SandboxState};
use super::{DriverError, StartRequest, Stats};

pub const LOCAL: &str = "local";

pub struct NodeRouter {
    store: Arc<Store>,
    /// 本机启动器。本机执行关闭时为空。
    local: Option<Arc<dyn Launcher>>,
    /// 已连接的远端节点（第 3 批由节点会话注册）。
    remote: RwLock<HashMap<String, Arc<dyn Launcher>>>,
    /// 实例 → 节点。归属创建后不变。
    owners: RwLock<HashMap<String, String>>,
    /// 跨节点 TCP 的对接端：实例换代、停止、清理时关闭经过 Main 的旧流（20，第 5 批）。
    relay: std::sync::OnceLock<Arc<crate::node::relay::Relay>>,
}

/// 从 `aos-<实例 ID>-e<代次>` 解出实例 ID。
pub fn instance_of(runtime_id: &str) -> Option<&str> {
    let rest = runtime_id.strip_prefix("aos-")?;
    let (inst, epoch) = rest.rsplit_once("-e")?;
    (!inst.is_empty() && !epoch.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit()))
        .then_some(inst)
}

impl NodeRouter {
    pub fn new(store: Arc<Store>, local: Option<Arc<dyn Launcher>>) -> Arc<Self> {
        Arc::new(Self {
            store,
            local,
            remote: RwLock::new(HashMap::new()),
            owners: RwLock::new(HashMap::new()),
            relay: std::sync::OnceLock::new(),
        })
    }

    pub fn set_relay(&self, r: Arc<crate::node::relay::Relay>) {
        let _ = self.relay.set(r);
    }

    /// 关闭实例代次满足 `pred` 的跨节点流。
    fn close_flows(&self, runtime_id: &str, pred: impl Fn(i64, i64) -> bool) {
        let (Some(r), Some(inst)) = (self.relay.get(), instance_of(runtime_id)) else {
            return;
        };
        if let Some(e) = crate::node::rpc::runtime_epoch(inst, runtime_id) {
            r.close(inst, |flow| pred(flow, e));
        }
    }

    pub fn local(&self) -> Option<&Arc<dyn Launcher>> {
        self.local.as_ref()
    }

    /// 注册或替换一个远端节点的启动器。
    pub fn set_remote(&self, node: &str, launcher: Option<Arc<dyn Launcher>>) {
        let mut g = self.remote.write().unwrap_or_else(|e| e.into_inner());
        match launcher {
            Some(l) => {
                g.insert(node.to_string(), l);
            }
            None => {
                g.remove(node);
            }
        }
    }

    /// 实例所属节点。查不到时为空。
    pub fn owner(&self, instance: &str) -> Option<String> {
        if let Some(n) = self
            .owners
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance)
        {
            return Some(n.clone());
        }
        let node = self.store.instance_node(instance).ok()?;
        self.owners
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(instance.to_string(), node.clone());
        Some(node)
    }

    /// 节点当前的启动器。节点不可用时返回原因。
    pub fn node(&self, node: &str) -> Result<Arc<dyn Launcher>, String> {
        if node == LOCAL {
            return self
                .local
                .clone()
                .ok_or_else(|| "node_offline：本机执行已关闭（[nodes] local = false）".into());
        }
        self.remote
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node)
            .cloned()
            .ok_or_else(|| format!("node_offline：节点 {node} 未连接"))
    }

    /// 节点是否可用及原因。
    pub fn availability(&self, node: &str) -> Result<(), String> {
        let l = self.node(node)?;
        match l.problem() {
            Some(p) => Err(p),
            None => Ok(()),
        }
    }

    fn for_instance(&self, instance: &str) -> Result<Arc<dyn Launcher>, String> {
        let node = self
            .owner(instance)
            .ok_or_else(|| format!("实例 {instance} 不存在"))?;
        self.node(&node)
    }

    fn for_sandbox(&self, runtime_id: &str) -> Result<Arc<dyn Launcher>, String> {
        let inst =
            instance_of(runtime_id).ok_or_else(|| format!("无法识别的沙箱 ID {runtime_id}"))?;
        self.for_instance(inst)
    }
}

#[async_trait]
impl Launcher for NodeRouter {
    fn name(&self) -> &'static str {
        self.local.as_ref().map(|l| l.name()).unwrap_or("real")
    }

    /// 全局问题：只在本机启动器自身有问题时报告。节点各自的问题见 `problem_for`。
    fn problem(&self) -> Option<String> {
        self.local.as_ref().and_then(|l| l.problem())
    }

    fn problem_for(&self, instance: &str) -> Option<String> {
        match self.for_instance(instance) {
            Ok(l) => l.problem_for(instance),
            Err(e) => Some(e),
        }
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        let l = self
            .for_instance(&req.instance)
            .map_err(DriverError::Unavailable)?;
        // 新的一代：旧代的流关闭。
        self.close_flows(&req.runtime_id, |flow, new| flow != new);
        l.launch(req).await
    }

    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        let l = self
            .for_instance(instance)
            .map_err(DriverError::Unavailable)?;
        l.bridge(instance, runtime_id).await
    }

    async fn exec(
        &self,
        instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        let l = self
            .for_instance(instance)
            .map_err(DriverError::Unavailable)?;
        l.exec(instance, runtime_id, argv).await
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        match self.for_sandbox(runtime_id) {
            Ok(l) => l.state(runtime_id).await,
            Err(_) => SandboxState::Unknown,
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        self.close_flows(runtime_id, |flow, e| flow == e);
        let l = self
            .for_sandbox(runtime_id)
            .map_err(DriverError::Unavailable)?;
        l.kill(runtime_id, force).await
    }

    async fn destroy(&self, instance: &str, runtime_id: &str) {
        self.close_flows(runtime_id, |flow, e| flow == e);
        match self.for_instance(instance) {
            Ok(l) => l.destroy(instance, runtime_id).await,
            Err(e) => tracing::warn!(instance, runtime_id, "无法清理沙箱：{e}"),
        }
    }

    fn leftover(&self, instance: &str, runtime_id: &str) -> bool {
        self.for_instance(instance)
            .is_ok_and(|l| l.leftover(instance, runtime_id))
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        self.for_sandbox(runtime_id).ok()?.stats(runtime_id).await
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        self.for_instance(instance)
            .ok()?
            .adopt(instance, runtime_id)
            .await
    }

    fn boot_id(&self, instance: &str) -> Option<String> {
        self.for_instance(instance).ok()?.boot_id(instance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_runtime_id() {
        assert_eq!(instance_of("aos-inst-abc-e12"), Some("inst-abc"));
        assert_eq!(instance_of("aos-inst-a-e1-e3"), Some("inst-a-e1"));
        assert_eq!(instance_of("aos-inst-abc-e"), None);
        assert_eq!(instance_of("aos-inst-abc-ex"), None);
        assert_eq!(instance_of("other-e1"), None);
    }

    #[tokio::test]
    async fn offline_node_is_unknown_not_missing() {
        let fx = crate::testutil::fixture();
        let inst = fx.store.get_instance(&fx.id).unwrap();
        let r = NodeRouter::new(fx.store.clone(), None);
        let rid = format!("aos-{}-e1", inst.id);
        assert_eq!(r.state(&rid).await, SandboxState::Unknown);
        assert!(matches!(
            r.kill(&rid, true).await,
            Err(DriverError::Unavailable(_))
        ));
        assert!(r.problem_for(&inst.id).unwrap().starts_with("node_offline"));
        assert!(r.boot_id(&inst.id).is_none());
        assert!(r.problem().is_none());
    }
}
