//! 执行节点的查看与新建时的节点检查（18）。见 docs/implementation/nodes.md。

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Actor, Control};
use crate::admin::{ApiError, ApiResult};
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

    /// 节点当前是否可用，不可用时给出 `node_offline` 开头的原因。
    pub fn node_availability(&self, node: &str) -> Result<(), String> {
        match self.nodes.get() {
            Some(r) => r.availability(node),
            // 模拟驱动只模拟本机节点。
            None if node == LOCAL => Ok(()),
            None => Err(format!("node_offline：节点 {node} 未连接")),
        }
    }

    /// 节点公布的基础系统。本机为 `[runtime] base_systems`。
    fn node_images(&self, n: &NodeRow) -> Vec<String> {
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

    fn node_view(&self, n: &NodeRow, instances: &[(String, String, String, bool)]) -> Value {
        let avail = if n.status == "revoked" {
            Err("node_revoked：节点已撤销".to_string())
        } else {
            self.node_availability(&n.id)
        };
        let (arch, version) = if n.kind == "local" {
            (
                Some(local_arch().to_string()),
                Some(env!("CARGO_PKG_VERSION").to_string()),
            )
        } else {
            (n.arch.clone(), n.version.clone())
        };
        let count = instances
            .iter()
            .filter(|(node, _, _, archived)| node == &n.id && !archived)
            .count();
        json!({
            "id": n.id,
            "name": n.name,
            "kind": n.kind,
            "status": n.status,
            "available": avail.is_ok(),
            "problem": avail.err(),
            "arch": arch,
            "version": version,
            "base_systems": self.node_images(n),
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
        if n.status == "revoked" {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node_revoked",
                format!("节点 {id} 已撤销"),
            ));
        }
        if let Err(why) = self.node_availability(&id) {
            return Err(ApiError::new(StatusCode::CONFLICT, "node_offline", why));
        }
        let images = self.node_images(&n);
        Ok((id, images))
    }
}
