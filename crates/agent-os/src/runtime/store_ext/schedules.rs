//! 提醒相关的 Runtime 存储。

use super::*;

impl Store {
    pub fn add_schedule(
        &self,
        id: &str,
        kind: &str,
        spec: &str,
        tz: Option<&str>,
        message: &str,
        next_at: &str,
    ) -> Result<String> {
        let sid = random_id("t");
        self.conn().execute(
            "INSERT INTO schedules (id, instance_id, kind, spec, tz, message, next_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![sid, id, kind, spec, tz, message, next_at, now()],
        )?;
        Ok(sid)
    }

    pub fn list_schedules(&self, id: Option<&str>) -> Result<Vec<ScheduleRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT id, instance_id, kind, spec, tz, message, next_at FROM schedules
                 WHERE instance_id=?1 OR ?1 IS NULL ORDER BY next_at, id",
            )?
            .query_map([id], |r| {
                Ok(ScheduleRow {
                    id: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    spec: r.get(3)?,
                    tz: r.get(4)?,
                    message: r.get(5)?,
                    next_at: r.get(6)?,
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok(rows)
    }

    pub fn remove_schedule(&self, id: &str, sid: &str) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM schedules WHERE instance_id=?1 AND id=?2",
            params![id, sid],
        )? > 0)
    }

    /// 提醒到期：写一条 `system.schedule` 事件（外部 ID 为 `计划@原定时刻`，所以不会
    /// 重复触发），并推进或删除计划。
    pub fn fire_schedule(
        &self,
        s: &ScheduleRow,
        due: &str,
        skipped: u64,
        next_at: Option<&str>,
    ) -> Result<()> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            // 读计划与投递之间，管理员可能已停止实例，脚本也可能已删除
            // 计划，或另一轮检查先推进了 next_at。与写事件放在同一事务核对。
            let current = tx
                .query_row(
                    "SELECT 1 FROM schedules s JOIN instances i ON s.instance_id=i.id
                 WHERE s.id=?1 AND s.instance_id=?2 AND s.next_at=?3 AND i.enabled=1
                   AND i.state IN ('waiting','thinking','executing')",
                    params![s.id, s.instance_id, s.next_at],
                    |_| Ok(()),
                )
                .optional()?;
            if current.is_none() {
                return Ok(());
            }
            let payload = json!({
                "kind": "schedule",
                "schedule_id": s.id,
                "text": s.message,
                "due": due,
                "skipped": skipped,
            });
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.schedule', ?2, ?3, NULL, ?4, 1) ON CONFLICT DO NOTHING",
                params![
                    s.instance_id,
                    format!("{}@{due}", s.id),
                    payload.to_string(),
                    ts
                ],
            )?;
            let seq = if inserted == 1 {
                Some(insert_timeline(
                    &tx,
                    &s.instance_id,
                    "system",
                    &ts,
                    &payload,
                )?)
            } else {
                None
            };
            match next_at {
                Some(n) => tx.execute(
                    "UPDATE schedules SET next_at=?2 WHERE id=?1",
                    params![s.id, n],
                )?,
                None => tx.execute("DELETE FROM schedules WHERE id=?1", [&s.id])?,
            };
            tx.commit()?;
            seq
        };
        if let Some(seq) = seq {
            self.item(&s.instance_id, seq);
        }
        Ok(())
    }
}
