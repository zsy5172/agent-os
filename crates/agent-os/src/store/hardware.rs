//! 已启用的硬件和授权（24）。独占由 `hardware_grants` 的主键保证。

use super::*;

#[derive(Debug, Clone, Serialize)]
pub struct Grant {
    pub instance_id: String,
    pub granted_by: String,
    pub granted_at: String,
    pub revoke_pending: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareRow {
    pub id: String,
    pub node_id: String,
    pub hw_key: String,
    pub kind: String,
    pub name: String,
    pub params: Value,
    pub label: String,
    pub detail: String,
    pub enabled_at: String,
    pub enabled_by: String,
    pub grant: Option<Grant>,
}

/// 管理员登记的 USB/IP 来源（24 第 5 批）。`id` 就是硬件 ID。
#[derive(Debug, Clone, Serialize)]
pub struct UsbipSource {
    pub id: String,
    pub node_id: String,
    pub host: String,
    pub port: u16,
    pub busid: String,
    pub vendor: String,
    pub product: String,
    pub added_at: String,
}

fn usbip_row(r: &db::Row) -> db::Result<UsbipSource> {
    Ok(UsbipSource {
        id: r.get(0)?,
        node_id: r.get(1)?,
        host: r.get(2)?,
        port: r.get::<i64>(3)? as u16,
        busid: r.get(4)?,
        vendor: r.get(5)?,
        product: r.get(6)?,
        added_at: r.get(7)?,
    })
}

const USBIP_COLS: &str =
    "id, node_id, host, port, busid, vendor, product, added_at FROM usbip_sources";

const COLS: &str = "h.id, h.node_id, h.hw_key, h.kind, h.name, h.params, h.label, h.detail, \
    h.enabled_at, h.enabled_by, g.instance_id, g.granted_by, g.granted_at, g.revoke_pending \
    FROM hardware h LEFT JOIN hardware_grants g ON g.hardware_id = h.id";

fn row(r: &db::Row) -> db::Result<HardwareRow> {
    let params: String = r.get(5)?;
    let instance: Option<String> = r.get(10)?;
    Ok(HardwareRow {
        id: r.get(0)?,
        node_id: r.get(1)?,
        hw_key: r.get(2)?,
        kind: r.get(3)?,
        name: r.get(4)?,
        params: serde_json::from_str(&params).unwrap_or(Value::Null),
        label: r.get(6)?,
        detail: r.get(7)?,
        enabled_at: r.get(8)?,
        enabled_by: r.get(9)?,
        grant: match instance {
            Some(instance_id) => Some(Grant {
                instance_id,
                granted_by: r.get(11)?,
                granted_at: r.get(12)?,
                revoke_pending: r.get(13)?,
            }),
            None => None,
        },
    })
}

pub struct NewHardware<'a> {
    pub node_id: &'a str,
    pub hw_key: &'a str,
    pub kind: &'a str,
    pub name: &'a str,
    pub params: &'a Value,
    pub label: &'a str,
    pub detail: &'a str,
    pub by: &'a str,
}

impl Store {
    pub fn list_hardware(&self) -> Result<Vec<HardwareRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(&format!("SELECT {COLS} ORDER BY h.name"))?
            .query_map((), row)?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 按 ID 或名称查找。
    pub fn get_hardware(&self, id_or_name: &str) -> Result<HardwareRow> {
        let conn = self.conn();
        conn.query_row(
            &format!("SELECT {COLS} WHERE h.id = ?1 OR h.name = ?1"),
            [id_or_name],
            row,
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// 启用。名称重复返回 `Conflict("hardware_name_taken")`，同一硬件已启用返回
    /// `Conflict("hardware_enabled")`。
    pub fn insert_hardware(&self, h: &NewHardware<'_>) -> Result<HardwareRow> {
        let id = crate::util::random_id("hw-");
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let name_taken: Option<String> = tx
                .query_row("SELECT id FROM hardware WHERE name = ?1", [h.name], |r| {
                    r.get(0)
                })
                .optional()?;
            if name_taken.is_some() {
                return Err(StoreError::Conflict("hardware_name_taken".into()));
            }
            let enabled: Option<String> = tx
                .query_row(
                    "SELECT id FROM hardware WHERE node_id = ?1 AND hw_key = ?2",
                    params![h.node_id, h.hw_key],
                    |r| r.get(0),
                )
                .optional()?;
            if enabled.is_some() {
                return Err(StoreError::Conflict("hardware_enabled".into()));
            }
            let res = tx.execute(
                "INSERT INTO hardware (id, node_id, hw_key, kind, name, params, label, detail,
                   enabled_at, enabled_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    h.node_id,
                    h.hw_key,
                    h.kind,
                    h.name,
                    h.params.to_string(),
                    h.label,
                    h.detail,
                    now(),
                    h.by
                ],
            );
            if let Err(e) = res {
                if e.is_unique_violation() {
                    return Err(StoreError::Conflict("hardware_name_taken".into()));
                }
                return Err(e.into());
            }
            tx.commit()?;
        }
        self.get_hardware(&id)
    }

    pub fn update_hardware(&self, id: &str, name: &str, params: &Value) -> Result<()> {
        let res = self.conn().execute(
            "UPDATE hardware SET name = ?2, params = ?3 WHERE id = ?1",
            params![id, name, params.to_string()],
        );
        match res {
            Ok(0) => Err(StoreError::NotFound),
            Ok(_) => Ok(()),
            Err(e) if e.is_unique_violation() => {
                Err(StoreError::Conflict("hardware_name_taken".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// 停用。有授权时返回 `Conflict(实例 ID)`。
    pub fn delete_hardware(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let holder: Option<String> = tx
            .query_row(
                "SELECT instance_id FROM hardware_grants WHERE hardware_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(i) = holder {
            return Err(StoreError::Conflict(i));
        }
        if tx.execute("DELETE FROM hardware WHERE id = ?1", [id])? == 0 {
            return Err(StoreError::NotFound);
        }
        tx.commit()?;
        Ok(())
    }

    /// 授权。已授权给这个实例时什么也不做，返回假；授权给别的实例时返回
    /// `Conflict(占用者的实例 ID)`。
    pub fn grant_hardware(&self, hw: &str, instance: &str, by: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let holder: Option<String> = tx
            .query_row(
                "SELECT instance_id FROM hardware_grants WHERE hardware_id = ?1",
                [hw],
                |r| r.get(0),
            )
            .optional()?;
        match holder {
            Some(i) if i == instance => return Ok(false),
            Some(i) => return Err(StoreError::Conflict(i)),
            None => {}
        }
        let res = tx.execute(
            "INSERT INTO hardware_grants (hardware_id, instance_id, granted_by, granted_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![hw, instance, by, now()],
        );
        if let Err(e) = res {
            if e.is_unique_violation() {
                drop(tx);
                let holder: String = conn.query_row(
                    "SELECT instance_id FROM hardware_grants WHERE hardware_id = ?1",
                    [hw],
                    |r| r.get(0),
                )?;
                return Err(StoreError::Conflict(holder));
            }
            return Err(e.into());
        }
        tx.commit()?;
        Ok(true)
    }

    /// 收回。授权不属于这个实例时返回假。
    pub fn revoke_hardware(&self, hw: &str, instance: &str) -> Result<bool> {
        let n = self.conn().execute(
            "DELETE FROM hardware_grants WHERE hardware_id = ?1 AND instance_id = ?2",
            params![hw, instance],
        )?;
        Ok(n > 0)
    }

    /// 节点离线时收回：记下待节点重连后生效（24）。
    pub fn mark_revoke_pending(&self, hw: &str, instance: &str) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE hardware_grants SET revoke_pending = 1
             WHERE hardware_id = ?1 AND instance_id = ?2",
            params![hw, instance],
        )?;
        Ok(n > 0)
    }

    /// 节点确认断开后删除待收回的授权行。
    pub fn finish_revoke(&self, hw: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM hardware_grants WHERE hardware_id = ?1 AND revoke_pending = 1",
            [hw],
        )?;
        Ok(())
    }

    /// 实例的全部授权。
    pub fn instance_hardware(&self, instance: &str) -> Result<Vec<HardwareRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(&format!(
                "SELECT {COLS} WHERE g.instance_id = ?1 ORDER BY h.name"
            ))?
            .query_map([instance], row)?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_usbip_sources(&self) -> Result<Vec<UsbipSource>> {
        let conn = self.conn();
        let rows = conn
            .prepare(&format!("SELECT {USBIP_COLS} ORDER BY added_at, id"))?
            .query_map((), usbip_row)?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_usbip_source(&self, id: &str) -> Result<UsbipSource> {
        self.conn()
            .query_row(
                &format!("SELECT {USBIP_COLS} WHERE id = ?1"),
                [id],
                usbip_row,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 登记来源。已登记返回 `Conflict("usbip_exists")`。
    pub fn insert_usbip_source(&self, s: &UsbipSource) -> Result<()> {
        let res = self.conn().execute(
            "INSERT INTO usbip_sources (id, node_id, host, port, busid, vendor, product, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                s.id,
                s.node_id,
                s.host,
                i64::from(s.port),
                s.busid,
                s.vendor,
                s.product,
                s.added_at
            ],
        );
        match res {
            Ok(_) => Ok(()),
            Err(e) if e.is_unique_violation() => Err(StoreError::Conflict("usbip_exists".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// 移除来源。已启用时返回 `Conflict("hardware_enabled")`。
    pub fn delete_usbip_source(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let enabled: Option<String> = tx
            .query_row("SELECT id FROM hardware WHERE hw_key = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        if enabled.is_some() {
            return Err(StoreError::Conflict("hardware_enabled".into()));
        }
        let n = tx.execute("DELETE FROM usbip_sources WHERE id = ?1", [id])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        tx.commit()?;
        Ok(())
    }
}
