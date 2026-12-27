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

/// 一封需要回复的来信。
struct Letter {
    event: i64,
    /// 同一个收件人的来信，这一项相同：一封回复就能一起答复。
    who: String,
}

fn letter(payload: &str) -> Option<Letter> {
    let p: Value = serde_json::from_str(payload).ok()?;
    if !crate::runtime::context::wants_reply(&p) {
        return None;
    }
    let of = |v: &Value| v.as_str().unwrap_or("").to_string();
    let source = of(&p["source"]);
    let who = match source.as_str() {
        AGENT => of(&p["sender_instance"]),
        crate::store::CONSOLE => String::new(),
        _ if p["im"].is_object() => of(&p["im"]["chat_key"]),
        _ => of(&p["from"]),
    };
    Some(Letter {
        event: p["event_seq"].as_i64()?,
        who: format!("{source} {who}"),
    })
}

/// 模型上一次停下来等待时已经看到哪里：直接回复，或成功的 `agent wait`。回答没有发出、又被
/// 提醒叫醒的不算停下。
fn seen_at_last_wait(tx: &Conn, id: &str, upto: i64) -> Result<i64> {
    let stopped = tx
        .query_row(
            "SELECT t.seq FROM timeline t LEFT JOIN scripts s ON s.instance_id=t.instance_id
                AND s.id=json_extract(t.payload,'$.script_id')
             WHERE t.instance_id=?1 AND t.seq<=?2 AND (
                (t.type='generation' AND json_extract(t.payload,'$.final_answer') IS NOT NULL
                   AND json_extract(t.payload,'$.reminded') IS NULL)
                OR (t.type='observation' AND s.wait=1
                    AND CAST(json_extract(t.payload,'$.exit') AS BIGINT)=0))
             ORDER BY t.seq DESC LIMIT 1",
            params![id, upto],
            |r| r.get::<i64>(0),
        )
        .optional()?;
    let Some(stopped) = stopped else {
        return Ok(0);
    };
    Ok(tx
        .query_row(
            "SELECT CAST(json_extract(payload,'$.upto') AS BIGINT) FROM timeline
             WHERE instance_id=?1 AND type='generation' AND seq<=?2 ORDER BY seq DESC LIMIT 1",
            params![id, stopped],
            |r| r.get::<Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .unwrap_or(0))
}

/// 序号在 `after` 之后、`upto` 为止还没有回复或追问过的来信，新的在前。
fn open_letters(tx: &Conn, id: &str, after: i64, upto: i64) -> Result<Vec<Letter>> {
    let st = tx.prepare(
        "SELECT t.payload FROM timeline t
         WHERE t.instance_id=?1 AND t.type='message.in' AND t.seq>?2 AND t.seq<=?3
           AND NOT EXISTS (SELECT 1 FROM outbox o WHERE o.instance_id=t.instance_id
             AND o.reply_to=CAST(json_extract(t.payload,'$.event_seq') AS BIGINT)
             AND o.kind IN ('reply','ask'))
         ORDER BY t.seq DESC LIMIT 20",
    )?;
    let rows: Vec<String> = st
        .query_map(params![id, after, upto], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows.iter().filter_map(|p| letter(p)).collect())
}

/// 唤醒模型的不是来信时，它的话多半是要告诉谁：最近一封没有回复的，都回复过就取最近一封
/// 用户来信，再没有就取最近一封来信。
fn likely_letter(tx: &Conn, id: &str, upto: i64) -> Result<Option<i64>> {
    if let Some(l) = open_letters(tx, id, 0, upto)?.first() {
        return Ok(Some(l.event));
    }
    let st = tx.prepare(
        "SELECT payload FROM timeline WHERE instance_id=?1 AND type='message.in' AND seq<=?2
         ORDER BY seq DESC LIMIT 50",
    )?;
    let rows: Vec<String> = st
        .query_map(params![id, upto], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let letters: Vec<Letter> = rows.iter().filter_map(|p| letter(p)).collect();
    let user = letters.iter().find(|l| !l.who.starts_with(AGENT));
    Ok(user.or(letters.first()).map(|l| l.event))
}

/// 刚写的最终回答没有发出去时，写给模型看的话。没有可以回复的来信时返回 `None`。同一次唤醒
/// 只提醒一次。
fn unsent_notice(
    tx: &Conn,
    id: &str,
    upto: i64,
    reason: &str,
    open: &[Letter],
) -> Result<Option<String>> {
    let how = |m: &str| {
        format!("用 agent reply --to {m} <<'EOF' 发出，正文从下一行开始，最后一行只写 EOF")
    };
    let ids = || {
        let v: Vec<String> = open.iter().rev().map(|l| format!("m{}", l.event)).collect();
        v.join("、")
    };
    let text = match reason {
        "no_target" => match likely_letter(tx, id, upto)? {
            Some(m) => format!(
                "刚才的回答没有发给任何人：叫醒你的不是要回复的来信。要告诉对方就{}，再 agent wait；没有要说的，执行一次 agent wait",
                how(&format!("m{m}"))
            ),
            None => return Ok(None),
        },
        "ambiguous" => format!(
            "刚才的回答没有发出：{} 来自不同的人，都在等回复，分不清是回答哪一封。逐封{}，都处理完再 agent wait",
            ids(),
            how("消息 ID")
        ),
        "explicit_reply" if !open.is_empty() => format!(
            "刚才的回答没有发出：最近的来信已经回复过，{} 还没有。要回复它就{}；还没做完就接着做，不用回复就执行一次 agent wait",
            ids(),
            how("消息 ID")
        ),
        "peer: too_large" => {
            "刚才的回答没有发出：消息不能超过 64 KB。写短一些再回复，长内容放进文件".into()
        }
        _ => return Ok(None),
    };
    let reminded = tx
        .query_row(
            "SELECT 1 FROM timeline WHERE json_extract(payload,'$.unsent') IS NOT NULL
               AND seq=(SELECT seq FROM timeline WHERE instance_id=?1 AND wake=1 AND seq<=?2
                 ORDER BY seq DESC LIMIT 1)",
            params![id, upto],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok((!reminded).then_some(text))
}

pub(crate) struct NativeReply<'a> {
    pub epoch: i64,
    pub decision: i64,
    pub upto: i64,
    pub had_wake: bool,
    pub generation: Value,
    pub body: &'a str,
    /// Responses 的消息阶段，重放时原样带回（26）。
    pub phase: Option<&'a str>,
    pub peer_limit: i64,
}

impl Store {
    /// 正文、出站、交付位置和等待状态在一次事务里结算。新来信先提交时留给下一轮。没有发出去的
    /// 回答，模型自己看不出来，所以同时写一条会叫醒它的提醒。
    pub(crate) fn finish_native_reply(&self, id: &str, r: NativeReply<'_>) -> Result<()> {
        let mut generation = r.generation;
        let (seqs, auto) = {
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
            let mut open = Vec::new();
            let auto = match &target {
                Some((event, peer)) => {
                    let since = seen_at_last_wait(&tx, id, r.upto)?;
                    open = open_letters(&tx, id, since, r.upto)?;
                    let several = open.iter().any(|l| l.who != open[0].who);
                    if several && open.iter().any(|l| l.event == *event) {
                        AutoReply::skipped("ambiguous")
                    } else {
                        let peer = peer.as_deref();
                        AutoReply::send(&tx, id, *event, peer, r.body, r.peer_limit, None)?
                    }
                }
                None => AutoReply::skipped("no_target"),
            };
            let notice = match &auto.reason {
                Some(why) => unsent_notice(&tx, id, r.upto, why, &open)?,
                None => None,
            };
            generation["final_answer"] = json!(r.body);
            if let Some(phase) = r.phase {
                generation["message_phase"] = json!(phase);
            }
            generation["auto_reply_to"] = json!(target.map(|(seq, _)| format!("m{seq}")));
            generation["out_id"] = json!(auto.out_id);
            generation["delivered"] = json!(auto.out_id.is_some());
            generation["reason"] = json!(auto.reason);
            if notice.is_some() {
                generation["reminded"] = json!(true);
            }
            let seq = insert_timeline(&tx, id, "generation", &ts, &generation)?;
            let mut seqs = vec![(id.to_string(), seq)];
            if let Some(text) = notice {
                let notice =
                    json!({"kind": "notice", "text": text, "reply_reminder": true, "unsent": true});
                let seq = crate::store::insert_system(&tx, id, &notice, true, true)?;
                seqs.push((id.into(), seq));
            }
            tx.commit()?;
            (seqs, auto)
        };
        auto.notify(self, id, seqs);
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }
}
