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

    pub fn insert_port(&self, port: u16, instance: &str, target: u16, name: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO instance_ports (port, instance_id, target, name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![i64::from(port), instance, i64::from(target), name, now()],
        )?;
        Ok(())
    }

    pub fn rename_port(&self, port: u16, name: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instance_ports SET name = ?2 WHERE port = ?1",
            params![i64::from(port), name],
        )?;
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
