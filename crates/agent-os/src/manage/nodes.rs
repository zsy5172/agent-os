//! 执行节点的查看与新建时的节点检查（18）。见 docs/implementation/nodes.md。

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Actor, Control};
use crate::admin::{ApiError, ApiResult};
use crate::node::hub::NodeHub;
use crate::store::{NodeRow, StoreError};
use crate::supervisor::nodes::{LOCAL, NodeRouter};

/// 当前程序的架构，按 09 的写法。
pub fn local_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
}

impl Control {
    /// 由服务在建立沙箱驱动后设置。模拟驱动不设置。
    pub fn set_nodes(&self, router: Arc<NodeRouter>) {
        let _ = self.nodes.set(router);
    }

    pub fn node_router(&self) -> Option<&Arc<NodeRouter>> {
        self.nodes.get()
    }

    pub fn set_node_hub(&self, hub: Arc<NodeHub>) {
        let _ = self.node_hub.set(hub);
    }

    pub fn node_hub(&self) -> Option<&Arc<NodeHub>> {
        self.node_hub.get()
    }

    pub(crate) fn online(&self, node: &str) -> bool {
        self.node_hub.get().is_some_and(|h| h.is_online(node))
    }

    /// 远端节点的问题（19 第 2 批），按文档的顺序。
    fn remote_problem(&self, n: &NodeRow) -> String {
        match n.status.as_str() {
            "revoked" => return "node_revoked：节点已撤销".into(),
            "left" => return "node_left：节点已退出".into(),
            _ => {}
        }
        if !self.online(&n.id) {
            if let Some(why) = self.node_hub.get().and_then(|h| h.refused(&n.id)) {
                return format!("node_offline：{why}");
            }
            return format!("node_offline：节点 {} 未连接", n.id);
        }
        // 本次会话的第一份上报到达前，库里的检查结果可能是空的或旧的。
        if !self.node_hub.get().is_some_and(|h| h.has_reported(&n.id)) {
            return "node_offline：节点还没有上报检查结果".into();
        }
        // 运行方式的检查决定可选的方式（25），虚拟机和容器有一种可用就行。
        let checks = checks_of(n);
        let missing: Vec<String> = checks
            .iter()
            .filter(|c| c.get("ok") == Some(&Value::Bool(false)))
            .filter(|c| {
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                !name.starts_with("isolation:")
            })
            .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
        if !missing.is_empty() {
            return format!("node_offline：节点缺少：{}", missing.join("、"));
        }
        if let Some(p) = crate::supervisor::isolation::choices(&checks).problem() {
            return format!("node_offline：{p}");
        }
        // 程序版本可以不同，新启动的实例要能和 Main 握手（09）。旧工具不报告范围，留给握手。
        let range = n.report.get("daemon_protocol").cloned();
        let (lo, hi) = (crate::protocol::VERSION_MIN, crate::protocol::VERSION_MAX);
        if let Some((a, b)) = range.and_then(|v| serde_json::from_value::<(u32, u32)>(v).ok())
            && crate::protocol::negotiate(a, b).is_none()
        {
            let older = if b < lo { "节点" } else { " Main " };
            return format!(
                "node_offline：节点的实例工具支持协议 {a}–{b}，Main 支持 {lo}–{hi}，请更新{older}的发行包"
            );
        }
        String::new()
    }

    /// 本机节点的运行方式检查（25），60 秒内复用上次结果。模拟驱动按两种都支持。
    pub(crate) fn local_isolation_checks(&self) -> Vec<Value> {
        let mut g = self
            .local_isolation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = g.as_ref()
            && at.elapsed() < std::time::Duration::from_secs(60)
        {
            return v.clone();
        }
        let cfg = self.config();
        let checks = if cfg.runtime.driver == crate::config::Driver::Sim {
            crate::supervisor::isolation::simulated(&cfg.runtime)
        } else {
            crate::supervisor::isolation::checks(&cfg.runtime)
        };
        let v: Vec<Value> = checks
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();
        *g = Some((std::time::Instant::now(), v.clone()));
        v
    }

    /// 节点的可用运行方式（25）。
    pub fn isolation_choices(&self, node: &str) -> crate::supervisor::isolation::Choices {
        let checks = if node == LOCAL {
            self.local_isolation_checks()
        } else {
            self.store
                .get_node(node)
                .map(|n| checks_of(&n))
                .unwrap_or_default()
        };
        crate::supervisor::isolation::choices(&checks)
    }

    /// 节点当前是否可用，不可用时给出 `node_offline` 开头的原因。
    pub fn node_availability(&self, node: &str) -> Result<(), String> {
        if node != LOCAL {
            let n = self
                .store
                .get_node(node)
                .map_err(|_| format!("node_offline：节点 {node} 不存在"))?;
            let p = self.remote_problem(&n);
            if !p.is_empty() {
                return Err(p);
            }
        }
        match self.nodes.get() {
            Some(r) => r.availability(node),
            // 模拟驱动只模拟本机节点。
            None if node == LOCAL => Ok(()),
            None => Err(format!("node_offline：节点 {node} 未连接")),
        }
    }

    /// 节点公布的基础系统。本机为 `[runtime] base_systems`。
    pub(super) fn node_images(&self, n: &NodeRow) -> Vec<String> {
        if n.kind == "local" {
            return self.config().runtime.base_systems.clone();
        }
        n.report
            .get("base_systems")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn node_view_pub(
        &self,
        n: &NodeRow,
        instances: &[(String, String, String, bool)],
    ) -> Value {
        self.node_view(n, instances)
    }

    /// 跨节点转发的状态（20，第 5 批）：截获的子网、冲突和问题。
    fn relay_view(&self, n: &NodeRow) -> Value {
        if n.kind == "local" {
            return self
                .node_hub
                .get()
                .and_then(|h| h.relay())
                .and_then(|r| r.local_mesh())
                .map(|m| m.report())
                .unwrap_or(Value::Null);
        }
        n.report.get("relay").cloned().unwrap_or(Value::Null)
    }

    fn node_view(&self, n: &NodeRow, instances: &[(String, String, String, bool)]) -> Value {
        let avail = if n.status == "revoked" {
            Err("node_revoked：节点已撤销".to_string())
        } else {
            self.node_availability(&n.id)
        };
        let (online, digest, synced) = if n.kind == "local" {
            (true, None, true)
        } else {
            let d = self.node_hub.get().and_then(|h| h.reported_digest(&n.id));
            let current = self
                .node_hub
                .get()
                .and_then(|h| h.endpoints().ok())
                .map(|(_, d)| d);
            let synced = d.is_some() && d == current;
            (self.online(&n.id), d, synced)
        };
        let (arch, version) = if n.kind == "local" {
            (
                Some(local_arch().to_string()),
                Some(crate::node::version().to_string()),
            )
        } else {
            (n.arch.clone(), n.version.clone())
        };
        let mut checks = checks_of(n);
        if n.kind == "local" {
            checks.retain(|c| {
                !c["name"]
                    .as_str()
                    .is_some_and(|x| x.starts_with("isolation:"))
            });
            checks.extend(self.local_isolation_checks());
        }
        let isolation = crate::supervisor::isolation::choices(&checks);
        let count = instances
            .iter()
            .filter(|(node, _, _, archived)| node == &n.id && !archived)
            .count();
        json!({
            "id": n.id,
            "name": n.name,
            "kind": n.kind,
            "status": n.status,
            "online": online,
            "endpoints_digest": digest,
            "endpoints_synced": synced,
            "checks": checks,
            "isolation": isolation,
            // 25：Main 所在机器不支持虚拟机时一直提示。
            "kvm_hint": n.kind == "local"
                && !isolation.available.contains(&crate::store::Isolation::Kvm),
            "available": avail.is_ok(),
            "problem": avail.err(),
            "arch": arch,
            "version": version,
            "protocol": self.node_hub.get().and_then(|h| h.protocol(&n.id)),
            "base_systems": self.node_images(n),
            "relay": self.relay_view(n),
            "instances": count,
            "last_seen_at": n.last_seen_at,
            "created_at": n.created_at,
            "revoked_at": n.revoked_at,
        })
    }

    pub fn nodes(&self, actor: &Actor) -> ApiResult<Value> {
        self.authorize(actor)?;
        let instances = self.store.node_instances()?;
        let items: Vec<Value> = self
            .store
            .list_nodes()?
            .iter()
            .map(|n| self.node_view(n, &instances))
            .collect();
        Ok(json!({ "items": items }))
    }

    pub fn node(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let n = self.store.get_node(id)?;
        let instances = self.store.node_instances()?;
        let mut v = self.node_view(&n, &instances);
        v["instance_list"] = json!(
            instances
                .iter()
                .filter(|(node, ..)| node == id)
                .map(|(_, iid, name, archived)| json!({"id": iid, "name": name, "archived": archived}))
                .collect::<Vec<_>>()
        );
        Ok(v)
    }

    /// 给节点加上机器资源、到它的延迟和运行中实例占用的配额（17）。远端逐台现查，
    /// 同时进行；离线、超时或程序太旧的节点这几项为空。
    pub async fn with_machines(&self, nodes: Vec<Value>) -> ApiResult<Vec<Value>> {
        let running: Vec<_> = self
            .store
            .list_instances(false)?
            .into_iter()
            .filter(|i| i.is_up())
            .collect();
        let queries = nodes.into_iter().map(|mut n| {
            let id = n["id"].as_str().unwrap_or_default().to_string();
            let on = running.iter().filter(|i| i.node_id == id);
            let (cpu, mem) = on.fold((0.0, 0), |(c, m), i| {
                (c + i.runtime_applied.cpu, m + i.runtime_applied.memory_mb)
            });
            n["allocated"] = json!({"cpu": cpu, "memory_mb": mem});
            async move {
                let (machine, latency) = if id == LOCAL {
                    let m = crate::machine::read(&self.config().runtime.data_dir);
                    (json!(m), json!(0))
                } else {
                    match self.node_hub().and_then(|h| h.launcher(&id)) {
                        None => (Value::Null, Value::Null),
                        Some(l) => match l.machine().await {
                            Ok((m, d)) => {
                                (json!(m), json!((d.as_secs_f64() * 10_000.0).round() / 10.0))
                            }
                            Err(e) => {
                                tracing::debug!(node = id, "查不到机器资源：{e}");
                                (Value::Null, Value::Null)
                            }
                        },
                    }
                };
                n["machine"] = machine;
                n["latency_ms"] = latency;
                n
            }
        });
        Ok(futures::future::join_all(queries).await)
    }

    /// 新建实例时确定并检查所属节点，返回节点 ID 和它公布的基础系统。
    pub(crate) fn create_node(&self, requested: Option<&str>) -> ApiResult<(String, Vec<String>)> {
        let id = match requested.filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None if self.config().nodes.local => LOCAL.to_string(),
            None => {
                return Err(ApiError::bad_request(
                    "node_required",
                    "本机执行已关闭（[nodes] local = false），新建实例须指定节点",
                ));
            }
        };
        let n = match self.store.get_node(&id) {
            Ok(n) => n,
            Err(StoreError::NotFound) => {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "node_not_found",
                    format!("节点 {id} 不存在"),
                ));
            }
            Err(e) => return Err(e.into()),
        };
        if n.status == "revoked" || n.status == "left" {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node_revoked",
                format!("节点 {id} 已撤销或已退出"),
            ));
        }
        if let Err(why) = self.node_availability(&id) {
            return Err(ApiError::new(StatusCode::CONFLICT, "node_offline", why));
        }
        let images = self.node_images(&n);
        Ok((id, images))
    }
}

fn checks_of(n: &NodeRow) -> Vec<Value> {
    n.report
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}
