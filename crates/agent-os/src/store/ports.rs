//! 实例申请的网页端口（pages.md）。

use super::*;

/// Main 上的 `port` 转到实例的 `target`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PortRow {
    pub port: u16,
    pub instance_id: String,
    pub target: u16,
    pub name: String,
    pub created_at: String,
}

const COLS: &str = "port, instance_id, target, name, created_at FROM instance_ports";

fn row(r: &db::Row) -> db::Result<PortRow> {
    Ok(PortRow {
        port: r.get::<i64>(0)? as u16,
        instance_id: r.get(1)?,
        target: r.get::<i64>(2)? as u16,
        name: r.get(3)?,
        created_at: r.get(4)?,
    })
}

impl Store {
    pub fn list_ports(&self) -> Result<Vec<PortRow>> {
        Ok(self
            .conn()
            .prepare(&format!("SELECT {COLS} ORDER BY port"))?
            .query_map((), row)?
            .collect::<db::Result<_>>()?)
    }

    pub fn instance_ports(&self, instance: &str) -> Result<Vec<PortRow>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {COLS} WHERE instance_id = ?1 ORDER BY port"
            ))?
            .query_map([instance], row)?
            .collect::<db::Result<_>>()?)
    }

    pub fn get_port(&self, port: u16) -> Result<Option<PortRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLS} WHERE port = ?1"),
                [i64::from(port)],
                row,
            )
            .optional()?)
    }

    /// 写入实例 `target` 端口的记录；已经有的改用新的端口和名称。
    pub fn save_port(&self, port: u16, instance: &str, target: u16, name: &str) -> Result<()> {
        // 申请者检查过实例后，归档可能已提交并清空了原来的端口。
        let saved = self.conn().execute(
            "INSERT INTO instance_ports (port, instance_id, target, name, created_at)
             SELECT ?1, id, ?3, ?4, ?5 FROM instances WHERE id = ?2 AND archived = 0
             ON CONFLICT (instance_id, target) DO UPDATE SET port=excluded.port, name=excluded.name",
            params![i64::from(port), instance, i64::from(target), name, now()],
        )?;
        if saved == 0 {
            return Err(StoreError::Conflict("archived".into()));
        }
        Ok(())
    }

    pub fn delete_port(&self, port: u16) -> Result<()> {
        self.conn().execute(
            "DELETE FROM instance_ports WHERE port = ?1",
            [i64::from(port)],
        )?;
        Ok(())
    }
}
