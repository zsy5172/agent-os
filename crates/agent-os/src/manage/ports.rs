//! 网页端口的申请和收回（pages.md）。

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::{Actor, Control};
use crate::admin::pages::Pages;
use crate::admin::{ApiError, ApiResult};
use crate::store::{Network, PortRow};

/// 每个实例最多同时申请的端口（自定）。
const PER_INSTANCE: usize = 10;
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

    /// 实例为自己的 `target` 端口申请一个网址。重复申请返回原来的端口。
    pub async fn open_port(
        &self,
        actor: &Actor,
        instance: &str,
        target: u16,
        name: Option<&str>,
    ) -> ApiResult<Value> {
        let inst = self.live_instance(instance)?;
        if inst.runtime_applied.network != Network::Lan {
            return Err(ApiError::conflict(
                "no_network",
                "这台电脑没有联网，不能申请端口",
            ));
        }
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
        let range = self.config().admin.page_ports.clone().ok_or_else(|| {
            super::forbidden("pages_off", "管理员关闭了网页端口（page_ports = \"off\"）")
        })?;
        let gate = pages.gate.lock().await;
        let mine = self.store.instance_ports(instance)?;
        let known = mine.iter().find(|r| r.target == target);
        let kept = known.filter(|r| pages.listen(r.port, instance).is_ok());
        let port = match kept {
            Some(r) => {
                if let Some(n) = name {
                    self.store.rename_port(r.port, n)?;
                }
                r.port
            }
            None => {
                if known.is_none() && mine.len() >= PER_INSTANCE {
                    return Err(ApiError::conflict(
                        "too_many_ports",
                        format!(
                            "最多同时申请 {PER_INSTANCE} 个端口，先用 agent port close 收回不用的"
                        ),
                    ));
                }
                let name = name.or(known.map(|r| r.name.as_str())).unwrap_or("");
                // 原来的端口被别的程序占了：换一个。
                if let Some(r) = known {
                    self.store.delete_port(r.port)?;
                }
                let port = self.take_port(pages, range, instance, target, name)?;
                self.audit(
                    actor,
                    "port_open",
                    Some(instance),
                    "success",
                    json!({"port": port, "target": target}),
                );
                port
            }
        };
        let row = self.store.get_port(port)?.ok_or_else(ApiError::not_found)?;
        drop(gate);
        let mut v = self.port_view(&row);
        v["reachable"] = json!(self.probe(instance, target).await);
        Ok(v)
    }

    /// 在范围里找一个没有申请过、也没被其他程序占用的端口，监听并记下。
    fn take_port(
        &self,
        pages: &Pages,
        range: std::ops::RangeInclusive<u16>,
        instance: &str,
        target: u16,
        name: &str,
    ) -> ApiResult<u16> {
        let taken: Vec<u16> = self.store.list_ports()?.iter().map(|r| r.port).collect();
        for port in range.filter(|p| !taken.contains(p)) {
            match pages.listen(port, instance) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                Err(e) => return Err(ApiError::internal(format!("监听端口 {port} 失败：{e}"))),
            }
            if let Err(e) = self.store.insert_port(port, instance, target, name) {
                pages.close(port);
                return Err(e.into());
            }
            return Ok(port);
        }
        Err(ApiError::conflict(
            "ports_exhausted",
            "没有空闲的端口了，请管理员收回不用的，或在配置里调大 page_ports",
        ))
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
        let _gate = match self.pages() {
            Some(p) => Some(p.gate.lock().await),
            None => None,
        };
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
