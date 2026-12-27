//! 网页端口的申请和收回（pages.md）。

use std::io;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::{Actor, Control};
use crate::admin::pages::Pages;
use crate::admin::{ApiError, ApiResult};
use crate::store::{Network, PortRow};

/// 每个实例最多同时申请的端口，免得写错的循环用光 Main 的端口和文件描述符（自定）。
const PER_INSTANCE: usize = 100;
/// 浏览器拒绝打开的端口（Fetch 标准的 bad ports），只列 1024 以上的。
const BLOCKED: [u16; 19] = [
    1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669,
    6679, 6697, 10080,
];
const NAME_MAX: usize = 40;
/// 申请后试连一次的期限（自定）。
const PROBE: Duration = Duration::from_secs(3);

impl Control {
    pub fn set_pages(&self, p: Arc<Pages>) {
        let _ = self.pages.set(p);
    }

    pub fn pages(&self) -> Option<&Arc<Pages>> {
        self.pages.get()
    }

    fn port_view(&self, r: &PortRow) -> Value {
        let pages = self.pages();
        json!({
            "port": r.port,
            "target": r.target,
            "name": r.name,
            "created_at": r.created_at,
            "url": pages.map(|p| p.url(r.port)),
            "listening": pages.is_some_and(|p| p.listening(r.port)),
        })
    }

    /// 实例已经申请的端口。
    pub fn port_views(&self, instance: &str) -> ApiResult<Vec<Value>> {
        let rows = self.store.instance_ports(instance)?;
        Ok(rows.iter().map(|r| self.port_view(r)).collect())
    }

    /// 实例为自己的 `target` 端口申请一个网址，用 Main 的 `port`，没写时用同一个端口号。
    /// 不能用时说明原因，由 Agent 换一个。重复申请返回原来的网址，写了别的 `port` 时换过去。
    pub async fn open_port(
        &self,
        actor: &Actor,
        instance: &str,
        target: u16,
        port: Option<u16>,
        name: Option<&str>,
    ) -> ApiResult<Value> {
        let row = self.reserve_port(actor, instance, target, port, name)?;
        let mut v = self.port_view(&row);
        v["reachable"] = json!(self.probe(instance, target).await);
        Ok(v)
    }

    fn reserve_port(
        &self,
        actor: &Actor,
        instance: &str,
        target: u16,
        port: Option<u16>,
        name: Option<&str>,
    ) -> ApiResult<PortRow> {
        let name = name.map(str::trim);
        if name.is_some_and(|n| n.chars().count() > NAME_MAX || n.chars().any(char::is_control)) {
            return Err(ApiError::bad_request(
                "invalid_name",
                format!("名称最多 {NAME_MAX} 个字，不能换行"),
            ));
        }
        let pages = self.pages().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "pages_unavailable",
                "管理页没有启动，不能申请端口",
            )
        })?;
        let _gate = pages.gate.lock().unwrap();
        let inst = self.live_instance(instance)?;
        if inst.runtime_applied.network != Network::Lan {
            return Err(ApiError::conflict(
                "no_network",
                "这台电脑没有联网，不能申请端口",
            ));
        }
        let range = self.config().admin.page_ports.clone().ok_or_else(|| {
            super::forbidden("pages_off", "管理员关闭了网页端口（page_ports = \"off\"）")
        })?;
        let mine = self.store.instance_ports(instance)?;
        let known = mine.iter().find(|r| r.target == target);
        let port = port.or(known.map(|r| r.port)).unwrap_or(target);
        if known.is_none() && mine.len() >= PER_INSTANCE {
            return Err(ApiError::conflict(
                "too_many_ports",
                format!("最多同时申请 {PER_INSTANCE} 个端口，先用 agent port close 收回不用的"),
            ));
        }
        let moved = known.is_none_or(|r| r.port != port);
        let problem = match moved {
            true => self.port_problem(&range, instance, port)?,
            false => None,
        };
        let problem = match problem {
            None => match pages.listen(port, instance) {
                Ok(()) => None,
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                    Some("Main 上有别的程序在用".to_string())
                }
                Err(e) => Some(format!("监听失败：{e}")),
            },
            p => p,
        };
        if let Some(why) = problem {
            let next = match self.free_port(pages, &range, port)? {
                Some(n) => format!("例如 agent port open {target} --as {n}"),
                None => format!("agent port open {target} --as 端口"),
            };
            return Err(ApiError::conflict(
                "port_unavailable",
                format!("不能用 {port} 端口：{why}。换一个再申请，{next}"),
            ));
        }
        let name = name.or(known.map(|r| r.name.as_str())).unwrap_or("");
        if let Err(e) = self.store.save_port(port, instance, target, name) {
            if moved {
                pages.close(port);
            }
            return Err(super::instances::store_err(e));
        }
        if moved {
            if let Some(r) = known {
                pages.close(r.port);
            }
            self.audit(
                actor,
                "port_open",
                Some(instance),
                "success",
                json!({"port": port, "target": target}),
            );
        }
        self.store.get_port(port)?.ok_or_else(ApiError::not_found)
    }

    /// 不试着监听就知道不能用的原因。
    fn port_problem(
        &self,
        range: &RangeInclusive<u16>,
        instance: &str,
        port: u16,
    ) -> ApiResult<Option<String>> {
        if !range.contains(&port) {
            let (a, b) = (range.start(), range.end());
            return Ok(Some(format!("只能用 {a}-{b}")));
        }
        if BLOCKED.contains(&port) {
            return Ok(Some("浏览器拒绝打开这个端口".into()));
        }
        if port == self.config().runtime.network.relay_port {
            return Ok(Some("Agent OS 自己要用".into()));
        }
        Ok(self
            .store
            .get_port(port)?
            .map(|r| match r.instance_id == instance {
                true => format!("已经用于本机 {} 端口的网页", r.target),
                false => "已经用于另一个实例的网页".into(),
            }))
    }

    /// 给 Agent 的建议：`port` 之后第一个现在能用的端口。80、443 从 8080、8443 找起。
    fn free_port(
        &self,
        pages: &Pages,
        range: &RangeInclusive<u16>,
        port: u16,
    ) -> ApiResult<Option<u16>> {
        let from = match port {
            0..1025 => port + 8000,
            p => p.saturating_add(1),
        };
        for p in (from.max(*range.start())..=*range.end()).take(200) {
            if self.port_problem(range, "", p)?.is_none() && pages.free(p) {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    async fn probe(&self, instance: &str, target: u16) -> bool {
        let Some(relay) = self.node_hub().and_then(|h| h.relay()) else {
            return false;
        };
        match tokio::time::timeout(PROBE, relay.open(instance, target)).await {
            Ok(Ok(mut conn)) => {
                let _ = conn.shutdown().await;
                true
            }
            _ => false,
        }
    }

    /// 收回。`target` 是实例自己的端口。
    pub async fn close_port(&self, actor: &Actor, instance: &str, target: u16) -> ApiResult<Value> {
        let _gate = self.pages().map(|p| p.gate.lock().unwrap());
        let row = self
            .store
            .instance_ports(instance)?
            .into_iter()
            .find(|r| r.target == target)
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("没有为 {target} 申请过端口"),
                )
            })?;
        self.store.delete_port(row.port)?;
        if let Some(p) = self.pages() {
            p.close(row.port);
        }
        self.audit(
            actor,
            "port_close",
            Some(instance),
            "success",
            json!({"port": row.port, "target": target}),
        );
        Ok(json!({"port": row.port, "target": target}))
    }
}
