//! Codex 后端事件相关的持久化操作。

use super::*;

impl Store {
    pub fn append_backend_event(
        &self,
        session: i64,
        request: Option<i64>,
        kind: &str,
        turn: Option<&str>,
        item: Option<&str>,
        content: &Value,
    ) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let seq = insert_event(&tx, session, request, kind, turn, item, content)?;
        tx.commit()?;
        Ok(seq)
    }

    /// 请求的自动回复目标来信的来源与发送方（追加的条件），从本批会话记录里找。
    /// 没有目标或找不到时返回 `None`。
    pub fn reply_target(&self, req: &BackendRequest) -> Result<Option<(String, String)>> {
        let Some(target) = req.auto_reply_to else {
            return Ok(None);
        };
        let conn = self.conn();
        for seq in &req.batch {
            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload FROM timeline WHERE instance_id=?1 AND seq=?2
                       AND type='message.in'",
                    params![req.instance_id, seq],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(p) = payload.and_then(|p| serde_json::from_str::<Value>(&p).ok()) else {
                continue;
            };
            if p["event_seq"].as_i64() == Some(target)
                && let (Some(source), Some(from)) = (p["source"].as_str(), p["from"].as_str())
            {
                return Ok(Some((source.to_string(), from.to_string())));
            }
        }
        Ok(None)
    }

    /// 请求最近一条事件是 `retry` 时返回其原因和时间（13 实现记录“重试与错误通知”）。
    pub fn retrying(&self, request: i64) -> Result<Option<(String, String)>> {
        let last: Option<(String, String, String)> = self
            .conn()
            .query_row(
                "SELECT kind, content, at FROM backend_events WHERE request_id=?1
                 ORDER BY session_id DESC, seq DESC LIMIT 1",
                [request],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(last.and_then(|(kind, content, at)| {
            (kind == "retry").then(|| {
                let v: Value = serde_json::from_str(&content).unwrap_or_default();
                (v["message"].as_str().unwrap_or("").to_string(), at)
            })
        }))
    }

    /// 序号大于 `after` 的事件，最多 `limit` 条；另返回最早保留的序号（日志被截断时
    /// 用来输出缺失范围）。给出 `request` 时只取这个请求的。
    pub fn backend_events(
        &self,
        session: i64,
        request: Option<i64>,
        after: i64,
        limit: i64,
    ) -> Result<(Vec<BackendEvent>, Option<i64>)> {
        let conn = self.conn();
        let first: Option<i64> = conn.query_row(
            "SELECT MIN(seq) FROM backend_events WHERE session_id=?1",
            [session],
            |r| r.get(0),
        )?;
        let rows = conn
            .prepare(
                "SELECT seq, request_id, kind, turn_id, item_id, content, at FROM backend_events
                 WHERE session_id=?1 AND seq>?2 AND (?4 IS NULL OR request_id=?4)
                 ORDER BY seq LIMIT ?3",
            )?
            .query_map(params![session, after, limit, request], |r| {
                let content: String = r.get(5)?;
                Ok(BackendEvent {
                    seq: r.get(0)?,
                    request_id: r.get(1)?,
                    kind: r.get(2)?,
                    turn_id: r.get(3)?,
                    item_id: r.get(4)?,
                    content: serde_json::from_str(&content).unwrap_or(Value::Null),
                    at: r.get(6)?,
                })
            })?
            .collect::<db::Result<_>>()?;
        Ok((rows, first))
    }
}
