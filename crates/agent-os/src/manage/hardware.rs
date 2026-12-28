//! 硬件的启用与授权（24，docs/implementation/hardware.md 第 1 批）。

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Actor, Control, forbidden};
use crate::admin::{ApiError, ApiResult};
use crate::hardware::source::{self, Remote, Source};
use crate::hardware::{Catalog, Kind};
use crate::node::rpc::Req;
use crate::store::{HardwareRow, NewHardware, StoreError};
use crate::supervisor::nodes::LOCAL;

/// 本机识别结果的缓存时间。
const LOCAL_TTL: Duration = Duration::from_secs(5);

fn unprocessable(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

fn invalid(message: impl Into<String>) -> ApiError {
    unprocessable("invalid_request", message)
}

fn admin_only(actor: &Actor) -> ApiResult<()> {
    if actor.is_agent() {
        return Err(forbidden("admin_only", "只有网页管理员可以执行这个操作"));
    }
    Ok(())
}

/// 名称：小写字母、数字和连字符，1–32 个字符，不以连字符开头或结尾。
pub fn valid_name(n: &str) -> bool {
    (1..=32).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
}

fn source_of(s: &crate::store::UsbipSource) -> Source {
    Source {
        host: s.host.clone(),
        port: s.port,
        busid: s.busid.clone(),
    }
}

fn source_detail(s: &crate::store::UsbipSource) -> String {
    format!(
        "USB/IP {}:{} 总线 {} · {}:{}",
        s.host, s.port, s.busid, s.vendor, s.product
    )
}

/// 规范化启用参数，拒绝未知字段（24：不接受路径和设备号）。
pub fn normalize_params(kind: Kind, p: &Value) -> ApiResult<Value> {
    let empty = serde_json::Map::new();
    let obj = match p {
        Value::Null => &empty,
        Value::Object(o) => o,
        _ => return Err(invalid("params 必须是对象")),
    };
    match kind {
        Kind::Usb | Kind::Serial | Kind::I2c => {
            if let Some(k) = obj.keys().next() {
                return Err(invalid(format!("这类硬件不接受参数 {k}")));
            }
            Ok(json!({}))
        }
        Kind::Gpio => {
            if let Some(k) = obj.keys().find(|k| {
                !matches!(
                    k.as_str(),
                    "direction" | "active_low" | "bias" | "safe" | "grace_secs"
                )
            }) {
                return Err(invalid(format!("GPIO 不接受参数 {k}")));
            }
            let p: crate::hardware::gpio::Params = serde_json::from_value(Value::Object(obj.clone()))
                .map_err(|_| {
                    invalid("GPIO 参数无效：direction 为 in 或 out，bias 为 as-is、pull-up、pull-down 或 disabled")
                })?;
            if p.safe > 1 {
                return Err(invalid("safe 只能是 0 或 1"));
            }
            if p.grace_secs > 3600 {
                return Err(invalid("grace_secs 须在 0–3600"));
            }
            let mut p = p;
            if p.direction == crate::hardware::gpio::Direction::In {
                p.safe = 0;
            }
            Ok(serde_json::to_value(p).unwrap_or(Value::Null))
        }
    }
}

impl Control {
    pub fn set_hw_links(&self, l: std::sync::Arc<super::hwlink::HwLinks>) {
        let _ = self.hw_links.set(l);
    }

    pub fn hw_links(&self) -> Option<&std::sync::Arc<super::hwlink::HwLinks>> {
        self.hw_links.get()
    }

    fn hw_kick(&self) {
        if let Some(l) = self.hw_links.get() {
            l.kick();
        }
    }

    /// 节点的硬件目录：本机直接识别（缓存 5 秒），远端取最后一次上报。
    pub fn hardware_catalog(&self, node: &str) -> Option<Catalog> {
        if node == LOCAL {
            let mut g = self
                .local_hardware
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((at, c)) = g.as_ref()
                && at.elapsed() < LOCAL_TTL
            {
                return Some(c.clone());
            }
            let cfg = self.config();
            let sim = cfg.runtime.driver == crate::config::Driver::Sim;
            let c = crate::hardware::catalog(&cfg.runtime.hardware, sim);
            *g = Some((Instant::now(), c.clone()));
            return Some(c);
        }
        let n = self.store.get_node(node).ok()?;
        serde_json::from_value(n.report.get("hardware")?.clone()).ok()
    }

    fn hardware_view(&self, h: &HardwareRow) -> Value {
        let holder = h.grant.as_ref().map(|g| {
            let name = self
                .store
                .get_instance(&g.instance_id)
                .map(|i| i.name)
                .unwrap_or_default();
            json!({"instance": g.instance_id, "name": name, "granted_by": g.granted_by,
                   "granted_at": g.granted_at, "revoke_pending": g.revoke_pending})
        });
        json!({
            "id": h.id, "node_id": h.node_id, "key": h.hw_key, "kind": h.kind, "name": h.name,
            "params": h.params, "label": h.label, "detail": h.detail,
            "enabled_at": h.enabled_at, "enabled_by": h.enabled_by, "grant": holder,
            "connected": self.hw_links.get().is_some_and(|l| l.active().contains(&h.id)),
            "ejected": self.hw_links.get().is_some_and(|l| l.is_ejected(&h.id)),
        })
    }

    /// `GET /api/nodes/{id}/hardware`。
    pub fn node_hardware(&self, actor: &Actor, node: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let n = self.store.get_node(node)?;
        let online = n.kind == "local" || self.online(node);
        let catalog = self.hardware_catalog(node);
        let enabled: Vec<HardwareRow> = self
            .store
            .list_hardware()?
            .into_iter()
            .filter(|h| h.node_id == node)
            .collect();
        let mut devices = Vec::new();
        if let Some(c) = &catalog {
            for d in &c.devices {
                let mut v = serde_json::to_value(d).unwrap_or(Value::Null);
                let row = enabled.iter().find(|h| h.hw_key == d.id);
                v["supported"] = json!(d.kind.supported());
                v["enabled"] = row.map_or(Value::Null, |h| self.hardware_view(h));
                devices.push(v);
            }
        }
        // 管理员登记的 USB/IP 来源（第 5 批）。
        let sources: Vec<crate::store::UsbipSource> = self
            .store
            .list_usbip_sources()?
            .into_iter()
            .filter(|s| s.node_id == node)
            .collect();
        for s in &sources {
            let row = enabled.iter().find(|h| h.hw_key == s.id);
            devices.push(json!({
                "id": s.id, "kind": "usb", "label": "USB/IP 来源",
                "detail": source_detail(s), "vendor": s.vendor, "product": s.product,
                "by_port": false, "interfaces": [], "state": "free", "supported": true,
                "source": {"host": s.host, "port": s.port, "busid": s.busid},
                "enabled": row.map_or(Value::Null, |h| self.hardware_view(h)),
            }));
        }
        // 管理员添加的 GPIO 引脚和 I²C 地址（第 3 批）。
        let added_kind = |h: &HardwareRow| matches!(h.kind.as_str(), "gpio" | "i2c");
        let added: Vec<Value> = enabled
            .iter()
            .filter(|h| added_kind(h))
            .map(|h| self.hardware_view(h))
            .collect();
        // 已启用但这次没有识别到的（拔出或节点离线）；序列号重复的另标出来。
        let replaced = |key: &str| {
            catalog
                .as_ref()
                .is_some_and(|c| c.devices.iter().any(|d| d.replaces.as_deref() == Some(key)))
        };
        let missing: Vec<Value> = enabled
            .iter()
            .filter(|h| !added_kind(h))
            .filter(|h| !sources.iter().any(|s| s.id == h.hw_key))
            .filter(|h| {
                catalog
                    .as_ref()
                    .is_none_or(|c| !c.devices.iter().any(|d| d.id == h.hw_key))
            })
            .map(|h| {
                let mut v = self.hardware_view(h);
                if replaced(&h.hw_key) {
                    v["conflict"] = json!(true);
                }
                v
            })
            .collect();
        Ok(json!({
            "node_id": node,
            "online": online,
            "reported": catalog.is_some(),
            "allow": catalog.as_ref().map(|c| json!(c.allow)),
            "allow_remote": catalog.as_ref().map(|c| c.allow_remote),
            "allow_usbip": catalog.as_ref().map(|c| c.allow_usbip),
            "devices": devices,
            "missing": missing,
            "added": added,
            "gpio": catalog.as_ref().map_or(json!([]), |c| json!(c.gpio)),
            "i2c": catalog.as_ref().map_or(json!([]), |c| json!(c.i2c)),
        }))
    }

    /// 在硬件所在节点上重新识别并检查。
    async fn check_on_node(
        &self,
        node: &str,
        key: &str,
        kind: Kind,
    ) -> ApiResult<crate::hardware::Checked> {
        let refused = |r: String| unprocessable("hardware_refused", r);
        if node == LOCAL {
            let cfg = self.config();
            let sim = cfg.runtime.driver == crate::config::Driver::Sim;
            let (hw, key) = (cfg.runtime.hardware.clone(), key.to_string());
            return tokio::task::spawn_blocking(move || {
                crate::hardware::check(&hw, sim, &key, kind)
            })
            .await
            .map_err(ApiError::internal)?
            .map_err(refused);
        }
        let launcher = self
            .node_hub()
            .and_then(|h| h.launcher(node))
            .ok_or_else(|| unprocessable("node_offline", format!("节点 {node} 未连接")))?;
        let v = launcher
            .hardware_check(key, kind)
            .await
            .map_err(|e| unprocessable("node_offline", e.to_string()))?;
        if let Some(r) = v.get("refused").and_then(Value::as_str) {
            return Err(refused(r.to_string()));
        }
        serde_json::from_value(v)
            .map_err(|e| unprocessable("node_offline", format!("节点答复无效：{e}")))
    }

    async fn check_added_on_node(
        &self,
        node: &str,
        kind: Kind,
        controller: &str,
        field: &str,
        number: u32,
    ) -> ApiResult<crate::hardware::Checked> {
        let refused = |r: String| unprocessable("hardware_refused", r);
        if node == LOCAL {
            let cfg = self.config();
            let sim = cfg.runtime.driver == crate::config::Driver::Sim;
            let (hw, c) = (cfg.runtime.hardware.clone(), controller.to_string());
            return tokio::task::spawn_blocking(move || {
                crate::hardware::check_added(&hw, sim, kind, &c, number)
            })
            .await
            .map_err(ApiError::internal)?
            .map_err(refused);
        }
        let launcher = self
            .node_hub()
            .and_then(|h| h.launcher(node))
            .ok_or_else(|| unprocessable("node_offline", format!("节点 {node} 未连接")))?;
        let v = launcher
            .hardware_call(crate::node::rpc::Req::HardwareCheck {
                key: String::new(),
                kind,
                controller: Some(controller.to_string()),
                line: (field == "line").then_some(number),
                address: (field == "address").then_some(number),
            })
            .await
            .map_err(|e| unprocessable("node_offline", e.to_string()))?;
        if let Some(r) = v.get("refused").and_then(Value::as_str) {
            return Err(refused(r.to_string()));
        }
        serde_json::from_value(v)
            .map_err(|e| unprocessable("node_offline", format!("节点答复无效：{e}")))
    }

    /// `POST /api/hardware/{hw}/eject`：弹出挂进容器的 U 盘（第 4 批）。
    pub async fn eject_hardware(&self, actor: &Actor, hw: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let h = self.store.get_hardware(hw)?;
        let not_connected = || ApiError::conflict("hardware_not_connected", "这个硬件现在没有接通");
        let g = h.grant.clone().ok_or_else(not_connected)?;
        let inst = self.store.get_instance(&g.instance_id)?;
        if inst.runtime_applied.isolation == crate::store::Isolation::Kvm {
            return Err(unprocessable(
                "hardware_eject_vm",
                "虚拟机里由实例自己卸载，卸载后收回授权即可",
            ));
        }
        let links = self.hw_links.get().ok_or_else(not_connected)?;
        let rid = inst.runtime_id.clone().ok_or_else(not_connected)?;
        if !links.active().contains(&h.id) {
            return Err(not_connected());
        }
        let r = if inst.node_id == LOCAL {
            match links.local_endpoint() {
                Some(ep) => ep.eject(&inst.id, &rid, &h.name).await,
                None => Err("本机执行已关闭".to_string()),
            }
        } else {
            match self.node_hub().and_then(|n| n.launcher(&inst.node_id)) {
                None => return Err(unprocessable("node_offline", "实例所在的节点未连接")),
                Some(l) => l
                    .hardware_call(crate::node::rpc::Req::HwEject {
                        instance: inst.id.clone(),
                        epoch: inst.epoch,
                        runtime_id: rid.clone(),
                        name: h.name.clone(),
                        release: false,
                    })
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            }
        };
        if let Err(e) = r {
            return Err(if e.contains("hardware_busy") {
                ApiError::conflict("hardware_busy", "U 盘仍有程序在用，先关闭它们再弹出")
            } else if e.contains("hardware_not_storage") {
                unprocessable("hardware_not_storage", "这个硬件不是挂进容器的 U 盘")
            } else {
                unprocessable("hardware_refused", e)
            });
        }
        links.mark_ejected(&h.id, format!("{}:{rid}", inst.id));
        self.audit(
            actor,
            "hardware.eject",
            Some(&inst.id),
            "success",
            json!({"hardware": h.name, "node": inst.node_id}),
        );
        Ok(self.hardware_view(&self.store.get_hardware(&h.id)?))
    }

    /// 读取设备列表和检查已选设备共用本机权限检查与节点答复校验。
    async fn usbip_query<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        node: &str,
        req: Req,
        local: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> ApiResult<T> {
        if node == LOCAL {
            let cfg = self.config();
            let hw = &cfg.runtime.hardware;
            if !hw.allows(Kind::Usb) || !hw.allow_usbip {
                return Err(unprocessable(
                    "hardware_usbip_closed",
                    "节点未开放 USB/IP 来源",
                ));
            }
            return tokio::task::spawn_blocking(local)
                .await
                .map_err(ApiError::internal)?
                .map_err(|e| unprocessable("hardware_refused", e.to_string()));
        }
        let launcher = self
            .node_hub()
            .and_then(|h| h.launcher(node))
            .ok_or_else(|| unprocessable("node_offline", format!("节点 {node} 未连接")))?;
        let listing = matches!(req, Req::UsbipList { .. });
        let v = launcher.hardware_call(req).await.map_err(|e| {
            if e.is_node_offline() {
                unprocessable("node_offline", e.to_string())
            } else if listing {
                unprocessable("hardware_refused", "节点无法列出设备，可手动填写总线号")
            } else {
                unprocessable("hardware_refused", e.to_string())
            }
        })?;
        if let Some(r) = v.get("refused").and_then(Value::as_str) {
            let code = if v["code"] == "hardware_usbip_closed" {
                "hardware_usbip_closed"
            } else {
                "hardware_refused"
            };
            return Err(unprocessable(code, r));
        }
        serde_json::from_value(v)
            .map_err(|_| unprocessable("hardware_refused", "节点的 USB/IP 答复无效"))
    }

    async fn probe_on_node(&self, node: &str, src: &Source) -> ApiResult<Remote> {
        let s = src.clone();
        self.usbip_query(
            node,
            Req::UsbipProbe {
                source: src.clone(),
            },
            move || source::probe(&s),
        )
        .await
    }

    fn usbip_address(&self, actor: &Actor, node: &str, body: &Value) -> ApiResult<(String, u16)> {
        admin_only(actor)?;
        let n = self.store.get_node(node)?;
        if n.status != "active" {
            return Err(unprocessable("node_offline", "节点已撤销或退出"));
        }
        if self
            .hardware_catalog(node)
            .is_some_and(|c| !c.allow_usbip || !c.allow.contains(&Kind::Usb))
        {
            return Err(unprocessable(
                "hardware_usbip_closed",
                "节点未开放 USB/IP 来源",
            ));
        }
        let host = body["host"].as_str().unwrap_or_default().trim().to_string();
        let port = match body.get("port") {
            None | Some(Value::Null) => 3240,
            Some(v) => v
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p != 0)
                .ok_or_else(|| invalid("port 须在 1–65535"))?,
        };
        if !source::valid_address(&host, port) {
            return Err(invalid("地址只能是主机名或 IP"));
        }
        Ok((host, port))
    }

    /// `POST /api/nodes/{id}/usbip/list`：只列出设备，不登记或导入。
    pub async fn list_usbip_devices(
        &self,
        actor: &Actor,
        node: &str,
        body: &Value,
    ) -> ApiResult<Value> {
        let (host, port) = self.usbip_address(actor, node, body)?;
        let items = self
            .usbip_query(
                node,
                Req::UsbipList {
                    host: host.clone(),
                    port,
                },
                move || source::list(&host, port),
            )
            .await?;
        Ok(json!({"items": items}))
    }

    /// `POST /api/nodes/{id}/usbip`：登记 USB/IP 来源（第 5 批）。
    pub async fn add_usbip_source(
        &self,
        actor: &Actor,
        node: &str,
        body: &Value,
    ) -> ApiResult<Value> {
        let (host, port) = self.usbip_address(actor, node, body)?;
        let src = Source {
            host,
            port,
            busid: body["busid"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        if !src.valid() {
            return Err(invalid("地址只能是主机名或 IP，总线号形如 1-1.2"));
        }
        let id = src.key();
        if self.store.get_usbip_source(&id).is_ok() {
            return Err(ApiError::conflict("usbip_exists", "这个来源已登记"));
        }
        let r = self.probe_on_node(node, &src).await?;
        let row = crate::store::UsbipSource {
            id: id.clone(),
            node_id: node.to_string(),
            host: src.host.clone(),
            port: src.port,
            busid: src.busid.clone(),
            vendor: r.vendor,
            product: r.product,
            added_at: crate::util::now(),
        };
        self.store.insert_usbip_source(&row).map_err(|e| match e {
            StoreError::Conflict(_) => ApiError::conflict("usbip_exists", "这个来源已登记"),
            other => other.into(),
        })?;
        self.audit(
            actor,
            "hardware.usbip_add",
            None,
            "success",
            json!({"node": node, "host": src.host, "port": src.port, "busid": src.busid}),
        );
        Ok(
            json!({"id": id, "node_id": node, "host": row.host, "port": row.port,
                  "busid": row.busid, "vendor": row.vendor, "product": row.product,
                  "detail": source_detail(&row)}),
        )
    }

    /// `DELETE /api/usbip/{source}`：移除来源，已启用时冲突。
    pub fn remove_usbip_source(&self, actor: &Actor, id: &str) -> ApiResult<Value> {
        admin_only(actor)?;
        let s = self.store.get_usbip_source(id)?;
        self.store.delete_usbip_source(id).map_err(|e| match e {
            StoreError::Conflict(_) => {
                ApiError::conflict("hardware_enabled", "这个来源已启用，先停用再移除")
            }
            other => other.into(),
        })?;
        self.audit(
            actor,
            "hardware.usbip_remove",
            None,
            "success",
            json!({"node": s.node_id, "host": s.host, "port": s.port, "busid": s.busid}),
        );
        Ok(json!({"ok": true}))
    }

    /// `GET /api/hardware/{hw}/activity`：是否接通和 GPIO 最近的写操作（第 3 批）。
    pub async fn hardware_activity(&self, actor: &Actor, hw: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let h = self.store.get_hardware(hw)?;
        let connected = self
            .hw_links
            .get()
            .is_some_and(|l| l.active().contains(&h.id));
        let ops = if h.kind != "gpio" {
            json!([])
        } else if h.node_id == LOCAL {
            crate::hardware::emul::activity(&h.hw_key)["ops"].clone()
        } else {
            match self.node_hub().and_then(|n| n.launcher(&h.node_id)) {
                None => {
                    return Ok(json!({"connected": connected, "ops": [], "error": "node_offline"}));
                }
                Some(l) => match l
                    .hardware_call(crate::node::rpc::Req::HwActivity {
                        key: h.hw_key.clone(),
                    })
                    .await
                {
                    Ok(v) => v["ops"].clone(),
                    Err(_) => {
                        return Ok(
                            json!({"connected": connected, "ops": [], "error": "node_offline"}),
                        );
                    }
                },
            }
        };
        Ok(json!({"connected": connected, "ops": ops}))
    }

    /// `POST /api/nodes/{id}/hardware`：启用。
    pub async fn enable_hardware(
        &self,
        actor: &Actor,
        node: &str,
        body: &Value,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let n = self.store.get_node(node)?;
        if n.status != "active" {
            return Err(unprocessable("node_offline", "节点已撤销或退出"));
        }
        let name = body["name"].as_str().unwrap_or_default();
        if !valid_name(name) {
            return Err(invalid("名称只能含小写字母、数字和连字符，1–32 个字符")
                .with(json!({"field": "name"})));
        }
        let added = match body["kind"].as_str() {
            Some("gpio") => Some((Kind::Gpio, "line")),
            Some("i2c") => Some((Kind::I2c, "address")),
            Some(_) => return Err(invalid("kind 只能是 gpio 或 i2c")),
            None => None,
        };
        let (kind, checked) = if let Some((kind, field)) = added {
            // 添加 GPIO 引脚或 I²C 地址：节点算出硬件 ID（第 3 批）。
            let controller = body["controller"]
                .as_str()
                .ok_or_else(|| invalid("缺少 controller"))?;
            let number = body[field]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| invalid(format!("缺少 {field}")))?;
            normalize_params(kind, &body["params"])?;
            let c = self
                .check_added_on_node(node, kind, controller, field, number)
                .await?;
            (kind, c)
        } else if let Some(s) = body["key"]
            .as_str()
            .and_then(|k| self.store.get_usbip_source(k).ok())
            .filter(|s| s.node_id == node)
        {
            // USB/IP 来源：再探测一次（第 5 批）。
            let r = self.probe_on_node(node, &source_of(&s)).await?;
            if r.vendor != s.vendor || r.product != s.product {
                return Err(unprocessable(
                    "hardware_refused",
                    "来源上的设备与登记时不同",
                ));
            }
            let c = crate::hardware::Checked {
                key: Some(s.id.clone()),
                kind: Kind::Usb,
                label: "USB/IP 来源".into(),
                detail: source_detail(&s),
                warning: None,
            };
            normalize_params(Kind::Usb, &body["params"])?;
            (Kind::Usb, c)
        } else {
            let key = body["key"].as_str().ok_or_else(|| invalid("缺少 key"))?;
            // 种类按节点的识别结果确定，再由节点核对。
            let kind = self
                .hardware_catalog(node)
                .and_then(|c| c.devices.iter().find(|d| d.id == key).map(|d| d.kind))
                .ok_or_else(|| unprocessable("hardware_refused", "硬件已不在"))?;
            normalize_params(kind, &body["params"])?;
            let mut c = self.check_on_node(node, key, kind).await?;
            c.key = Some(key.to_string());
            (kind, c)
        };
        let key = checked
            .key
            .clone()
            .ok_or_else(|| unprocessable("node_offline", "节点没有给出硬件 ID"))?;
        let key = key.as_str();
        let params = normalize_params(kind, &body["params"])?;
        let row = self
            .store
            .insert_hardware(&NewHardware {
                node_id: node,
                hw_key: key,
                kind: kind.as_str(),
                name,
                params: &params,
                label: &checked.label,
                detail: &checked.detail,
                by: &actor.label(),
            })
            .map_err(|e| match e {
                StoreError::Conflict(c) if c == "hardware_name_taken" => {
                    ApiError::conflict("hardware_name_taken", "名称已被使用")
                }
                StoreError::Conflict(_) => ApiError::conflict("hardware_enabled", "这个硬件已启用"),
                other => other.into(),
            })?;
        self.audit(
            actor,
            "hardware.enable",
            None,
            "success",
            json!({"hardware": name, "node": node, "kind": kind.as_str()}),
        );
        let mut v = self.hardware_view(&row);
        if let Some(w) = checked.warning {
            v["warning"] = json!(w);
        }
        Ok(v)
    }

    /// `PATCH /api/hardware/{hw}`。
    pub fn update_hardware(&self, actor: &Actor, hw: &str, body: &Value) -> ApiResult<Value> {
        admin_only(actor)?;
        let h = self.store.get_hardware(hw)?;
        let kind = Kind::parse(&h.kind).ok_or_else(|| ApiError::internal("未知种类"))?;
        let name = match body.get("name") {
            None => h.name.clone(),
            Some(v) => {
                let n = v.as_str().unwrap_or_default();
                if !valid_name(n) {
                    return Err(invalid("名称只能含小写字母、数字和连字符，1–32 个字符")
                        .with(json!({"field": "name"})));
                }
                n.to_string()
            }
        };
        let params = match body.get("params") {
            None => h.params.clone(),
            Some(p) => normalize_params(kind, p)?,
        };
        self.store
            .update_hardware(&h.id, &name, &params)
            .map_err(|e| match e {
                StoreError::Conflict(_) => {
                    ApiError::conflict("hardware_name_taken", "名称已被使用")
                }
                other => other.into(),
            })?;
        self.audit(
            actor,
            "hardware.update",
            None,
            "success",
            json!({"hardware": name, "previous": h.name, "node": h.node_id}),
        );
        Ok(self.hardware_view(&self.store.get_hardware(&h.id)?))
    }

    /// `DELETE /api/hardware/{hw}`：停用。
    pub fn disable_hardware(&self, actor: &Actor, hw: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let h = self.store.get_hardware(hw)?;
        match self.store.delete_hardware(&h.id) {
            Ok(()) => {}
            Err(StoreError::Conflict(inst)) => {
                return Err(ApiError::conflict("hardware_granted", "先收回授权再停用")
                    .with(json!({"instances": [inst]})));
            }
            Err(e) => return Err(e.into()),
        }
        self.audit(
            actor,
            "hardware.disable",
            None,
            "success",
            json!({"hardware": h.name, "node": h.node_id}),
        );
        Ok(json!({"ok": true}))
    }

    fn hardware_event(&self, instance: &str, action: &str, name: &str) {
        let payload = json!({"kind": "hardware", "action": action, "name": name});
        if let Err(e) = self.store.record_system(instance, payload, true, false) {
            tracing::warn!("记录硬件事件失败：{e}");
        }
    }

    /// `PUT /api/hardware/{hw}/grants/{instance}`。
    pub fn grant_hardware(&self, actor: &Actor, hw: &str, instance: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let h = self.store.get_hardware(hw)?;
        let inst = self.store.get_instance(instance)?;
        if inst.archived {
            return Err(unprocessable("instance_archived", "实例已归档"));
        }
        if inst.node_id != h.node_id
            && self
                .hardware_catalog(&h.node_id)
                .is_some_and(|c| !c.allow_remote)
        {
            return Err(unprocessable(
                "hardware_remote_closed",
                "硬件所在节点不允许其他节点上的实例使用它",
            ));
        }
        match self.store.grant_hardware(&h.id, instance, &actor.label()) {
            Ok(true) => {
                self.audit(
                    actor,
                    "hardware.grant",
                    Some(instance),
                    "success",
                    json!({"hardware": h.name, "node": h.node_id}),
                );
                self.hardware_event(instance, "granted", &h.name);
                if let Some(l) = self.hw_links.get() {
                    l.clear_ejected(&h.id);
                }
                self.hw_kick();
            }
            Ok(false) => {}
            Err(StoreError::Conflict(holder)) => {
                let name = self
                    .store
                    .get_instance(&holder)
                    .map(|i| i.name)
                    .unwrap_or_default();
                return Err(
                    ApiError::conflict("hardware_in_use", format!("已授权给 {name}"))
                        .with(json!({"holder": {"instance": holder, "name": name}})),
                );
            }
            Err(e) => return Err(e.into()),
        }
        Ok(self.hardware_view(&self.store.get_hardware(&h.id)?))
    }

    /// `DELETE /api/hardware/{hw}/grants/{instance}`。
    pub fn revoke_hardware(&self, actor: &Actor, hw: &str, instance: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let h = self.store.get_hardware(hw)?;
        // 硬件和实例在同一个离线节点上：数据不经过 Main，等节点重连后断开（24）。
        let pending = h.node_id != crate::supervisor::nodes::LOCAL
            && !self.online(&h.node_id)
            && self
                .store
                .get_instance(instance)
                .is_ok_and(|i| i.node_id == h.node_id);
        let done = if pending {
            self.store.mark_revoke_pending(&h.id, instance)?
        } else {
            self.store.revoke_hardware(&h.id, instance)?
        };
        if done {
            self.audit(
                actor,
                "hardware.revoke",
                Some(instance),
                "success",
                json!({"hardware": h.name, "node": h.node_id}),
            );
            self.hardware_event(instance, "revoked", &h.name);
            if let Some(l) = self.hw_links.get() {
                l.clear_ejected(&h.id);
            }
            self.hw_kick();
        } else {
            return Err(ApiError::not_found());
        }
        Ok(self.hardware_view(&self.store.get_hardware(&h.id)?))
    }

    /// `GET /api/instances/{id}/hardware`：实例的授权，以及可授权的硬件。
    pub fn instance_hardware(&self, actor: &Actor, instance: &str) -> ApiResult<Value> {
        self.authorize(actor)?;
        let inst = self.store.get_instance(instance)?;
        let all = self.store.list_hardware()?;
        let items: Vec<Value> = all.iter().map(|h| self.hardware_view(h)).collect();
        Ok(json!({
            "instance": inst.id,
            "items": items,
        }))
    }

    /// `agent admin hardware` 的列表。
    pub fn hardware_list(&self, actor: &Actor) -> ApiResult<Value> {
        self.authorize(actor)?;
        let items: Vec<Value> = self
            .store
            .list_hardware()?
            .iter()
            .map(|h| self.hardware_view(h))
            .collect();
        Ok(json!({"items": items}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_params() {
        for ok in ["meter", "a", "pump-1", "x2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "Meter", "a_b", "a.b", &"a".repeat(33)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(
            normalize_params(Kind::Usb, &Value::Null).unwrap(),
            json!({})
        );
        assert!(normalize_params(Kind::Usb, &json!({"path": "/dev/ttyUSB0"})).is_err());
        assert_eq!(
            normalize_params(Kind::Gpio, &json!({})).unwrap_err().code,
            "invalid_request"
        );
        assert_eq!(
            normalize_params(Kind::Gpio, &json!({"direction": "in", "safe": 1})).unwrap(),
            json!({"direction": "in", "active_low": false, "bias": "as-is", "safe": 0, "grace_secs": 10})
        );
        assert!(normalize_params(Kind::Gpio, &json!({"direction": "out", "safe": 2})).is_err());
        assert!(
            normalize_params(Kind::Gpio, &json!({"direction": "out", "grace_secs": 4000})).is_err()
        );
        assert!(
            normalize_params(
                Kind::Gpio,
                &json!({"direction": "out", "chip": "/dev/gpiochip0"})
            )
            .is_err()
        );
        assert_eq!(
            normalize_params(Kind::I2c, &Value::Null).unwrap(),
            json!({})
        );
        assert!(normalize_params(Kind::Serial, &json!({"baud": 1})).is_err());
    }
}
