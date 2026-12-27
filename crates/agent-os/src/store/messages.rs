//! 消息的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    /// 入站来信。按实例、来源和外部 ID 去重，提交后才确认接收（04）。
    pub fn insert_inbound(
        &self,
        instance: &str,
        source: &str,
        sender: &str,
        external_id: &str,
        body: &str,
    ) -> Result<Inbound> {
        self.insert_inbound_at(instance, source, sender, external_id, body, None)
    }

    /// 同 [`Store::insert_inbound`]，`sent_at` 为来信时刻，渲染时代替记录时间
    /// （确定性回放用它固定模型看到的时刻，见 replay.md）。
    pub fn insert_inbound_at(
        &self,
        instance: &str,
        source: &str,
        sender: &str,
        external_id: &str,
        body: &str,
        sent_at: Option<&str>,
    ) -> Result<Inbound> {
        self.insert_inbound_inner(instance, source, sender, external_id, body, (sent_at, None))
    }

    /// 内部语音委派仍是 console 来信；原始通话标记与入库、唤醒记录在同一事务中提交。
    pub(crate) fn insert_live_inbound(
        &self,
        instance: &str,
        sender: &str,
        external_id: &str,
        body: &str,
        call_id: &str,
    ) -> Result<Inbound> {
        self.insert_inbound_inner(
            instance,
            CONSOLE,
            sender,
            external_id,
            body,
            (None, Some(call_id)),
        )
    }

    fn insert_inbound_inner(
        &self,
        instance: &str,
        source: &str,
        sender: &str,
        external_id: &str,
        body: &str,
        (sent_at, live_call_id): (Option<&str>, Option<&str>),
    ) -> Result<Inbound> {
        let ts = now();
        let res = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1) ON CONFLICT DO NOTHING",
                params![instance, source, external_id, body, sender, ts],
            )?;
            let event_seq: i64 = tx.query_row(
                "SELECT seq FROM events WHERE instance_id=?1 AND source=?2 AND external_id=?3",
                params![instance, source, external_id],
                |r| r.get(0),
            )?;
            let message_id = format!("m{event_seq}");
            let timeline_seq = if inserted == 1 {
                let mut payload = json!({
                    "message_id": message_id,
                    "event_seq": event_seq,
                    "source": source,
                    "from": sender,
                    "body": body,
                });
                if let Some(at) = sent_at {
                    payload["sent_at"] = json!(at);
                }
                if let Some(call_id) = live_call_id {
                    payload["live_call_id"] = json!(call_id);
                }
                insert_timeline(&tx, instance, "message.in", &ts, &payload)?
            } else {
                tx.query_row(
                    "SELECT seq FROM timeline WHERE instance_id=?1 AND type='message.in'
                       AND json_extract(payload,'$.event_seq')=?2",
                    params![instance, event_seq],
                    |r| r.get(0),
                )
                .optional()?
                // 会话记录已过保留期清理，来信仍按重复处理。
                .unwrap_or(0)
            };
            tx.commit()?;
            Inbound {
                message_id,
                event_seq,
                timeline_seq,
                duplicate: inserted == 0,
            }
        };
        if !res.duplicate {
            self.notify(Notice::Item {
                instance: instance.into(),
                seq: res.timeline_seq,
            });
        }
        Ok(res)
    }

    /// 为已写入 `events` 的来信写会话记录并唤醒实例（22）。即时消息在附件写入工作区后
    /// 才调用；重复调用返回已有的会话记录序号。`extra` 合并进 `message.in` 的负载。
    pub fn publish_inbound(
        &self,
        instance: &str,
        event_seq: i64,
        source: &str,
        from: &str,
        body: &str,
        extra: Value,
    ) -> Result<i64> {
        let ts = now();
        let (seq, fresh) = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT seq FROM timeline WHERE instance_id=?1 AND type='message.in'
                       AND json_extract(payload,'$.event_seq')=?2",
                    params![instance, event_seq],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(seq) = existing {
                (seq, false)
            } else {
                let mut payload = json!({
                    "message_id": format!("m{event_seq}"),
                    "event_seq": event_seq,
                    "source": source,
                    "from": from,
                    "body": body,
                });
                if let (Value::Object(p), Value::Object(e)) = (&mut payload, extra) {
                    for (k, v) in e {
                        p.insert(k, v);
                    }
                }
                let seq = insert_timeline(&tx, instance, "message.in", &ts, &payload)?;
                tx.commit()?;
                (seq, true)
            }
        };
        if fresh {
            self.notify(Notice::Item {
                instance: instance.into(),
                seq,
            });
        }
        Ok(seq)
    }

    /// 出站回复。按原消息的入口路由，`console` 在宿主本地，提交即送达（16）。
    pub fn record_outbound(
        &self,
        instance: &str,
        kind: &str,
        reply_to: &str,
        body: &str,
    ) -> Result<(String, i64)> {
        self.record_outbound_keyed(instance, kind, reply_to, body, None)
            .map(|(id, seq, _)| (id, seq))
    }

    /// 同 [`Store::record_outbound`]，带幂等键时按 `(实例, 键)` 去重（17）：同一请求返回原
    /// 记录和 `true`，键用于不同请求时返回 `Conflict("idempotency")`。
    pub fn record_outbound_keyed(
        &self,
        instance: &str,
        kind: &str,
        reply_to: &str,
        body: &str,
        key: Option<&str>,
    ) -> Result<(String, i64, bool)> {
        if !matches!(kind, "reply" | "progress" | "ask") {
            return Err(StoreError::Invalid(format!("outbound kind {kind}")));
        }
        let event_seq: i64 = reply_to
            .strip_prefix('m')
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| StoreError::Invalid(format!("message id {reply_to}")))?;
        let ts = now();
        let digest = request_digest(&json!({"kind": kind, "reply_to": reply_to, "body": body}));
        let (out_id, seq) = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if let Some(k) = key {
                let prev: Option<(i64, Option<i64>, Option<String>)> = tx
                    .query_row(
                        "SELECT id, timeline_seq, digest FROM outbox
                         WHERE instance_id=?1 AND idem_key=?2",
                        params![instance, k],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                if let Some((id, seq, d)) = prev {
                    if d.as_deref() != Some(digest.as_str()) {
                        return Err(StoreError::Conflict("idempotency".into()));
                    }
                    return Ok((format!("r{id}"), seq.unwrap_or(0), true));
                }
            }
            let (id, seq) = insert_outbound(
                &tx,
                &OutboundRow {
                    instance,
                    kind,
                    event_seq,
                    body,
                    key,
                    digest: key.map(|_| digest.as_str()),
                    origin: OutboundOrigin::Explicit,
                    at: &ts,
                },
            )?;
            tx.commit()?;
            (format!("r{id}"), seq)
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok((out_id, seq, false))
    }

    pub fn set_outbound_status(&self, instance: &str, out_id: &str, status: &str) -> Result<()> {
        if !matches!(status, "queued" | "delivered" | "unknown" | "failed") {
            return Err(StoreError::Invalid(format!("status {status}")));
        }
        let id: i64 = out_id
            .strip_prefix('r')
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| StoreError::Invalid(out_id.into()))?;
        let seq: Option<i64> = {
            let conn = self.conn();
            conn.execute(
                "UPDATE outbox SET status=?3 WHERE id=?1 AND instance_id=?2",
                params![id, instance, status],
            )?;
            conn.query_row(
                "SELECT timeline_seq FROM outbox WHERE id=?1 AND instance_id=?2",
                params![id, instance],
                |r| r.get(0),
            )
            .optional()?
            .flatten()
        };
        let seq = seq.ok_or(StoreError::NotFound)?;
        self.notify(Notice::Update {
            instance: instance.into(),
            seq,
            status: status.into(),
        });
        Ok(())
    }
}
