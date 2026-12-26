//! 执行节点（18）的宿主存储读写；事务边界由 Store 保持。

use super::*;

/// 上报里运行中的沙箱。上报不可信：只认属于这个实例的 ID，不让一个节点借它影响别的实例。
fn running_of(instance: &str, item: &Value) -> Vec<(i64, String)> {
    let mut v: Vec<_> = item["running"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let r = r.as_str()?;
            Some((crate::node::rpc::runtime_epoch(instance, r)?, r.to_string()))
        })
        .collect();
    v.sort();
    v
}

impl Store {
    /// Main 的一项设置。
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM main_settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO main_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value=?2, updated_at=?3",
            params![key, value, now()],
        )?;
        Ok(())
    }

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

    /// 节点最后一次上报里的某个实例（第 3 批“节点上报的实例”）。
    fn reported_instance(&self, node: &str, instance: &str) -> Option<Value> {
        let n = self.get_node(node).ok()?;
        n.report["instances"]
            .as_array()?
            .iter()
            .find(|i| i["instance"] == instance)
            .cloned()
    }

    /// 节点最后一次上报里某个实例的最高代次。
    pub fn reported_epoch(&self, node: &str, instance: &str) -> Option<i64> {
        let item = self.reported_instance(node, instance)?;
        // 节点的绑定代次和现场代次（14：系统目录标识、现存 bundle）取较大值。
        let mut e = item["max_epoch"]
            .as_i64()
            .unwrap_or(0)
            .max(item["on_disk_epoch"].as_i64().unwrap_or(0));
        if let Some((x, _)) = running_of(instance, &item).last() {
            e = e.max(*x);
        }
        Some(e)
    }

    /// 节点最后一次上报里某个实例运行中的沙箱：代次和沙箱 ID，按代次排序。
    pub fn reported_sandboxes(&self, node: &str, instance: &str) -> Vec<(i64, String)> {
        self.reported_instance(node, instance)
            .map(|i| running_of(instance, &i))
            .unwrap_or_default()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_sandboxes_belong_to_the_instance() {
        let item = json!({"running": [
            "aos-inst-aaaaaaaaaaaa-e3",
            "aos-inst-bbbbbbbbbbbb-e9",
            "aos-inst-aaaaaaaaaaaa-e2",
            "other-e8",
            7,
        ]});
        assert_eq!(
            running_of("inst-aaaaaaaaaaaa", &item),
            [
                (2, "aos-inst-aaaaaaaaaaaa-e2".to_string()),
                (3, "aos-inst-aaaaaaaaaaaa-e3".to_string()),
            ]
        );
    }
}
