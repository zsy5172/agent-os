//! 会话记录与循环状态相关的 Runtime 存储。

use super::*;

impl Store {
    /// `agent inbox`：最近的来信。
    pub fn recent_messages(&self, id: &str, limit: i64) -> Result<Vec<crate::store::TimelineRow>> {
        let mut rows = self.timeline_filtered(id, "message.in", limit)?;
        rows.reverse();
        Ok(rows)
    }

    fn timeline_filtered(
        &self,
        id: &str,
        kind: &str,
        limit: i64,
    ) -> Result<Vec<crate::store::TimelineRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND type=?2 ORDER BY seq DESC LIMIT ?3",
            )?
            .query_map(params![id, kind, limit], |r| {
                let payload: String = r.get(4)?;
                Ok(crate::store::TimelineRow {
                    seq: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    at: r.get(3)?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    /// 出站回执状态：`queued`、`delivered` 或 `unknown`（02）。
    pub fn outbound_status(&self, id: &str, out_id: &str) -> Result<String> {
        let n: i64 = out_id
            .strip_prefix('r')
            .and_then(|s| s.parse().ok())
            .ok_or(StoreError::NotFound)?;
        Ok(self.conn().query_row(
            "SELECT status FROM outbox WHERE id=?1 AND instance_id=?2",
            params![n, id],
            |r| r.get(0),
        )?)
    }

    /// 循环状态只在运行中的三种状态之间切换，并且代次未变。
    pub fn set_loop_state(&self, id: &str, epoch: i64, state: &str) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE instances SET state=?3, updated_at=?4 WHERE id=?1 AND epoch=?2 AND enabled=1
               AND state IN ('waiting','thinking','executing') AND state != ?3",
            params![id, epoch, state, now()],
        )?;
        if n > 0 {
            self.notify(Notice::State {
                instance: id.into(),
            });
        }
        Ok(n > 0)
    }

    /// 序号大于 `after` 的最近一条观察对应的脚本结果：`(是否请求等待, 退出码, 是否转后台)`。
    pub fn latest_observation_after(
        &self,
        id: &str,
        after: i64,
    ) -> Result<Option<(bool, Option<i64>, bool)>> {
        let row: Option<String> = self
            .conn()
            .query_row(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='observation' AND seq>?2
                 ORDER BY seq DESC LIMIT 1",
                params![id, after],
                |r| r.get(0),
            )
            .optional()?;
        let Some(p) = row else { return Ok(None) };
        let v: Value = serde_json::from_str(&p).unwrap_or(Value::Null);
        let background = v.get("background").is_some_and(|b| !b.is_null());
        let exit = v.get("exit").and_then(Value::as_i64);
        let script = v.get("script_id").and_then(Value::as_str).unwrap_or("");
        let wait: bool = self
            .conn()
            .query_row(
                "SELECT wait FROM scripts WHERE instance_id=?1 AND id=?2",
                params![id, script],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        Ok(Some((wait, exit, background)))
    }

    pub fn latest_timeline_seq(&self, id: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM timeline WHERE instance_id=?1",
            [id],
            |r| r.get(0),
        )?)
    }
}
