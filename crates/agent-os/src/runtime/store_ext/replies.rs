//! 原生和 Codex 的最终答复与本轮生成一起提交。出站使用显式回复的入口和实例间限流。

use super::*;
use crate::manage::peers::{Outgoing, Written, after_deliver, auto_reply_allowed, deliver_tx};
use crate::store::{AGENT, OutboundOrigin, OutboundRow, insert_outbound};

#[derive(Default)]
pub(crate) struct AutoReply {
    pub out_id: Option<String>,
    pub reason: Option<String>,
    local: Option<i64>,
    peer: Option<Written>,
}

impl AutoReply {
    pub fn skipped(why: &str) -> Self {
        Self {
            reason: Some(why.into()),
            ..Self::default()
        }
    }

    pub fn send(
        tx: &Conn,
        id: &str,
        target: i64,
        peer: Option<&str>,
        answer: &str,
        peer_limit: i64,
        request_id: Option<i64>,
    ) -> Result<Self> {
        // 只认目标来信的回复和追问，暂停中的也算。进度和给别人的回复均不算。
        let answered = tx
            .query_row(
                "SELECT 1 FROM outbox WHERE instance_id=?1 AND reply_to=?2
                   AND kind IN ('reply','ask') AND (?3=1 OR request_id IS NULL) LIMIT 1",
                params![id, target, request_id.is_none()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if answered {
            return Ok(Self::skipped("explicit_reply"));
        }
        let (origin, key) = match request_id {
            Some(r) => (OutboundOrigin::Codex(r), format!("auto:r{r}")),
            None => (OutboundOrigin::Native, random_id("auto:")),
        };
        if let Some(peer) = peer {
            let m = Outgoing {
                from: id,
                target: peer,
                kind: "reply",
                reply_to: Some(target),
                body: answer,
                key: &key,
            };
            return match deliver_tx(tx, &m, peer_limit, origin) {
                Ok(w) => Ok(Self {
                    out_id: Some(w.delivered.out_id.clone()),
                    peer: Some(w),
                    ..Self::default()
                }),
                Err(e) if e.status.is_server_error() => Err(StoreError::Invalid(format!(
                    "自动回复写入失败：{}",
                    e.message
                ))),
                Err(e) => {
                    tracing::info!(instance = id, ?request_id, "自动回复未投递：{}", e.message);
                    Ok(Self::skipped(&format!("peer: {}", e.code)))
                }
            };
        }
        if request_id.is_some()
            && let Some(prev) = tx
                .query_row(
                    "SELECT id FROM outbox WHERE instance_id=?1 AND idem_key=?2",
                    params![id, key],
                    |r| r.get::<i64>(0),
                )
                .optional()?
        {
            return Ok(Self {
                out_id: Some(format!("r{prev}")),
                ..Self::default()
            });
        }
        match insert_outbound(
            tx,
            &OutboundRow {
                instance: id,
                kind: "reply",
                event_seq: target,
                body: answer,
                key: Some(&key),
                digest: None,
                origin,
                at: &now(),
            },
        ) {
            Ok((out, seq)) => Ok(Self {
                out_id: Some(format!("r{out}")),
                local: Some(seq),
                ..Self::default()
            }),
            Err(StoreError::NotFound) => Ok(Self::skipped("message_missing")),
            Err(e) => Err(e),
        }
    }

    /// 按会话顺序通知。自动回复后的生成记录也须先于限流触发的暂停通知。
    pub fn notify(self, store: &Store, id: &str, following: Vec<(String, i64)>) {
        if let Some(mut w) = self.peer {
            w.seqs.extend(following);
            after_deliver(store, id, &w.delivered.target, &w);
        } else {
            if let Some(seq) = self.local {
                store.item(id, seq);
            }
            store.notify_items(&following);
        }
    }
}

/// 工具调用及恢复后仍能找到触发本轮的来信。只看模型收到的最后一条唤醒，
/// 未回复提示延续本轮。定时、普通通知、作业结束和其他 Agent 的回复都截断此前目标。
fn native_target(tx: &Conn, id: &str, upto: i64) -> Result<Option<(i64, Option<String>)>> {
    let target = tx
        .query_row(
            "SELECT e.seq, e.source, e.sender, json_extract(t.payload,'$.kind')
             FROM timeline t JOIN events e ON e.instance_id=t.instance_id
                AND e.seq=CAST(json_extract(t.payload,'$.event_seq') AS BIGINT)
             WHERE t.seq=(SELECT seq FROM timeline WHERE instance_id=?1 AND wake=1 AND seq<=?2
                    AND NOT (type='system' AND json_extract(payload,'$.reply_reminder') IS NOT NULL)
                    ORDER BY seq DESC LIMIT 1) AND t.type='message.in'",
            params![id, upto],
            |r| {
                let source: String = r.get(1)?;
                let kind: Option<String> = r.get(3)?;
                if source.is_empty() || !auto_reply_allowed(&source, kind.as_deref().unwrap_or(""))
                {
                    return Ok(None);
                }
                let peer = if source == AGENT {
                    let Some(sender) = r.get::<Option<String>>(2)? else {
                        return Ok(None);
                    };
                    Some(sender)
                } else {
                    None
                };
                Ok(Some((r.get(0)?, peer)))
            },
        )
        .optional()?;
    Ok(target.flatten())
}

pub(crate) struct NativeReply<'a> {
    pub epoch: i64,
    pub decision: i64,
    pub upto: i64,
    pub had_wake: bool,
    pub generation: Value,
    pub body: &'a str,
    pub peer_limit: i64,
}

impl Store {
    /// 正文、出站、交付位置和等待状态在一次事务里结算。新来信先提交时留给下一轮。
    pub(crate) fn finish_native_reply(&self, id: &str, r: NativeReply<'_>) -> Result<()> {
        let mut generation = r.generation;
        let (seq, auto) = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            // 重到的旧结果不能因为又有新来信就打断正在处理它的下一轮。
            let delivered = tx
                .query_row(
                    "SELECT delivered_seq FROM instances WHERE id=?1",
                    [id],
                    |r| r.get::<i64>(0),
                )
                .optional()?;
            if delivered.is_none_or(|seq| seq >= r.upto) {
                return Ok(());
            }
            if let Some(seq) =
                context::cancel_if_interrupted(&tx, id, r.epoch, r.decision, r.upto, &generation)?
            {
                tx.commit()?;
                self.item(id, seq);
                return Ok(());
            }
            let ts = now();
            let n = tx.execute(
                "UPDATE instances SET delivered_seq=?2, rounds=CASE WHEN ?3 THEN 0 ELSE rounds END,
                   state='waiting', updated_at=?6
                 WHERE id=?1 AND epoch=?4 AND decision=?5 AND delivered_seq<?2
                   AND backend='native' AND enabled=1 AND state IN ('waiting','thinking','executing')",
                params![id, r.upto, r.had_wake, r.epoch, r.decision, ts],
            )?;
            if n == 0 {
                return Ok(());
            }
            let target = native_target(&tx, id, r.upto)?;
            let auto = match &target {
                Some((event, peer)) => {
                    AutoReply::send(&tx, id, *event, peer.as_deref(), r.body, r.peer_limit, None)?
                }
                None => AutoReply::skipped("no_target"),
            };
            generation["final_answer"] = json!(r.body);
            generation["auto_reply_to"] = json!(target.map(|(seq, _)| format!("m{seq}")));
            generation["out_id"] = json!(auto.out_id);
            generation["delivered"] = json!(auto.out_id.is_some());
            generation["reason"] = json!(auto.reason);
            let seq = insert_timeline(&tx, id, "generation", &ts, &generation)?;
            tx.commit()?;
            (seq, auto)
        };
        auto.notify(self, id, vec![(id.into(), seq)]);
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }
}
