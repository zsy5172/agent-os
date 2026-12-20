//! 执行节点（18）的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    pub fn list_nodes(&self) -> Result<Vec<NodeRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(&format!(
                "{NODE_COLS} ORDER BY kind = 'remote', created_at, id"
            ))?
            .query_map((), node_row)?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 节点最后一次上报里某个实例的最高代次（第 3 批“节点上报的实例”）。
    pub fn reported_epoch(&self, node: &str, instance: &str) -> Option<i64> {
        let n = self.get_node(node).ok()?;
        let item = n.report["instances"]
            .as_array()?
            .iter()
            .find(|i| i["instance"] == instance)?
            .clone();
        // 节点的绑定代次和现场代次（14：系统目录标识、现存 bundle）取较大值。
        let mut e = item["max_epoch"]
            .as_i64()
            .unwrap_or(0)
            .max(item["on_disk_epoch"].as_i64().unwrap_or(0));
        for r in item["running"].as_array().into_iter().flatten() {
            if let Some(x) = r
                .as_str()
                .and_then(|r| r.rsplit_once("-e"))
                .and_then(|(_, e)| e.parse::<i64>().ok())
            {
                e = e.max(x);
            }
        }
        Some(e)
    }

    pub fn get_node(&self, id: &str) -> Result<NodeRow> {
        let conn = self.conn();
        conn.query_row(&format!("{NODE_COLS} WHERE id=?1"), [id], node_row)
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 实例所属节点。归属创建后不变，调用方可以缓存。
    pub fn instance_node(&self, instance: &str) -> Result<String> {
        let conn = self.conn();
        conn.query_row(
            "SELECT node_id FROM instances WHERE id=?1",
            [instance],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// 每个节点的实例：`(节点 ID, 实例 ID, 名称, 是否归档)`。
    pub fn node_instances(&self) -> Result<Vec<(String, String, String, bool)>> {
        let conn = self.conn();
        let rows = conn
            .prepare("SELECT node_id, id, name, archived FROM instances ORDER BY created_at, id")?
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }
}
