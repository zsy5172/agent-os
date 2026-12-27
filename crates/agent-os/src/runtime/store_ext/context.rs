//! 循环与上下文窗口相关的 Runtime 存储。

use super::*;

const FORGET_NATIVE: &str =
    "UPDATE scripts SET native=NULL WHERE instance_id=?1 AND native IS NOT NULL";

impl Store {
    pub fn loop_state(&self, id: &str) -> Result<LoopState> {
        self.conn()
            .query_row(
                "SELECT epoch, decision, state, enabled, runtime_id, delivered_seq, window_start,
                   window_snapshot, window_summary, rounds, compact_warn
                 FROM instances WHERE id=?1",
                [id],
                |r| {
                    Ok(LoopState {
                        epoch: r.get(0)?,
                        decision: r.get(1)?,
                        state: r.get(2)?,
                        enabled: r.get(3)?,
                        runtime_id: r.get(4)?,
                        delivered_seq: r.get(5)?,
                        window_start: r.get(6)?,
                        window_snapshot: r.get(7)?,
                        window_summary: r.get(8)?,
                        rounds: r.get(9)?,
                        compact_warn: r.get(10)?,
                    })
                },
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 是否有序号大于 `after` 的唤醒记录。
    pub fn has_wake_after(&self, id: &str, after: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM timeline WHERE instance_id=?1 AND wake=1 AND seq>?2 LIMIT 1",
                params![id, after],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// 是否有序号大于 `after` 的用户来信（`console` 和网关入口）。其他实例经
    /// `agent` 入口发来的消息不打断生成和前台脚本（17）。
    pub fn has_message_after(&self, id: &str, after: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM timeline WHERE instance_id=?1 AND type='message.in' AND seq>?2
                   AND COALESCE(json_extract(payload,'$.source'),'') <> 'agent' LIMIT 1",
                params![id, after],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// 窗口起点之后、序号不大于 `upto` 的会话记录。
    pub fn window_rows(
        &self,
        id: &str,
        after: i64,
        upto: i64,
    ) -> Result<Vec<crate::store::TimelineRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 AND seq<=?3 ORDER BY seq",
            )?
            .query_map(params![id, after, upto], |r| {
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

    /// 这条路由能重放的附件，按脚本 ID。
    pub fn native_outputs(&self, id: &str, route: &Route) -> Result<HashMap<String, Native>> {
        let conn = self.conn();
        let rows = conn
            .prepare("SELECT id, native FROM scripts WHERE instance_id=?1 AND native IS NOT NULL")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<Vec<(String, String)>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(script, v)| Some((script, serde_json::from_str::<Native>(&v).ok()?)))
            .filter(|(_, n)| n.route == *route)
            .collect())
    }

    /// 提供方拒绝后丢掉已有的附件，之后的请求不再带，免得每一轮都先失败一次。
    pub fn forget_native(&self, id: &str) -> Result<()> {
        self.conn().execute(FORGET_NATIVE, [id])?;
        Ok(())
    }

    /// 一次生成结束且不派发脚本（失败、截断、拒绝、没有正文）：在同一事务里写生成
    /// 记录并把交付位置推进到 `upto`。请求里含新的唤醒记录时，连续轮数复位。
    pub fn finish_generation(
        &self,
        id: &str,
        generation: &Value,
        upto: i64,
        had_wake: bool,
    ) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_timeline(&tx, id, "generation", &ts, generation)?;
            tx.execute(
                "UPDATE instances SET delivered_seq=CASE WHEN delivered_seq > ?2 THEN delivered_seq ELSE ?2 END,
                   rounds=CASE WHEN ?3 THEN 0 ELSE rounds END WHERE id=?1",
                params![id, upto, had_wake],
            )?;
            tx.commit()?;
            seq
        };
        self.item(id, seq);
        Ok(seq)
    }

    pub fn set_compact_warn(&self, id: &str, v: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET compact_warn=?2 WHERE id=?1",
            params![id, v],
        )?;
        Ok(())
    }

    /// 开始新窗口：记录起点、记忆快照与压缩摘要，压缩提醒复位。
    pub fn start_window(
        &self,
        id: &str,
        start: i64,
        snapshot: Option<i64>,
        summary: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET window_start=?2, window_snapshot=?3, window_summary=?4,
               compact_warn=0 WHERE id=?1",
            params![id, start, snapshot, summary],
        )?;
        Ok(())
    }

    /// 上下文压缩：在一个事务里写入压缩记录并推进窗口起点。实例代次或窗口起点已经
    /// 变化（停机、换代、改后端或别处已压缩）时不写，返回 `false`。
    pub fn record_compaction(
        &self,
        id: &str,
        epoch: i64,
        window_start: i64,
        payload: Value,
        start: i64,
        summary: &str,
    ) -> Result<bool> {
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE instances SET window_start=?4, window_snapshot=NULL, window_summary=?5,
                   compact_warn=0
                 WHERE id=?1 AND epoch=?2 AND window_start=?3 AND enabled=1 AND backend='native'",
                params![id, epoch, window_start, start, summary],
            )?;
            if n != 1 {
                return Ok(false);
            }
            // 新窗口里没有这些脚本了，附件用不上。
            tx.execute(FORGET_NATIVE, [id])?;
            let seq = crate::store::insert_system(&tx, id, &payload, false, false)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: id.into(),
            seq,
        });
        Ok(true)
    }

    pub fn set_window_snapshot(&self, id: &str, snapshot: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET window_snapshot=?2 WHERE id=?1",
            params![id, snapshot],
        )?;
        Ok(())
    }

    /// 保存记忆快照，相同内容只存一份，返回快照 ID。
    pub fn put_memory_snapshot(&self, id: &str, digest: &str, content: &str) -> Result<i64> {
        let conn = self.conn();
        if let Some(sid) = conn
            .query_row(
                "SELECT id FROM memory_snapshots WHERE instance_id=?1 AND digest=?2
                 ORDER BY id DESC LIMIT 1",
                params![id, digest],
                |r| r.get(0),
            )
            .optional()?
        {
            return Ok(sid);
        }
        Ok(conn.query_row(
            "INSERT INTO memory_snapshots (instance_id, digest, content, created_at) VALUES (?1, ?2, ?3, ?4)
             RETURNING id",
            params![id, digest, content, now()],
            |r| r.get(0),
        )?)
    }

    pub fn memory_snapshot_by_id(&self, sid: i64) -> Result<Option<(String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT digest, content FROM memory_snapshots WHERE id=?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
}
