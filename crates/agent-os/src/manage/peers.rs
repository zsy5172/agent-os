//! 实例间消息：投递、暂停与恢复（17）。
//!
//! 发送方的出站记录和接收方的入站事件在同一个事务里写入，提交即送达。去重按发送实例和
//! 键（`outbox` 的唯一约束），接收方 `events` 的部分唯一索引兜底。

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::{Actor, Control};
use crate::admin::timeline::MAX_MESSAGE;
use crate::admin::{ApiError, ApiResult};
use crate::db::{Conn, OptionalExtension, params};
use crate::store::{self, AGENT, Notice, insert_timeline};
use crate::util::now;

/// 一条要发出的实例间消息。
pub struct Outgoing<'a> {
    pub from: &'a str,
    pub target: &'a str,
    /// `send`、`reply`、`progress`、`ask`。
    pub kind: &'a str,
    /// 回复类消息回复的入站事件（发送方 `events.seq`）。
    pub reply_to: Option<i64>,
    pub body: &'a str,
    pub key: &'a str,
}

/// 发出的结果。
#[derive(Debug, Clone)]
pub struct Delivered {
    pub out_id: String,
    /// `delivered` 或 `held`。
    pub status: String,
    pub target: String,
    /// 接收方的入站编号，暂停时没有。
    pub message_id: Option<String>,
    pub duplicate: bool,
}

impl Delivered {
    pub fn json(&self) -> Value {
        json!({
            "out_id": self.out_id,
            "status": self.status,
            "target": self.target,
            "message_id": self.message_id,
            "duplicate": self.duplicate,
        })
    }
}

/// 同键的已有出站记录：编号、状态、目标、摘要、对方入站序号。
type PrevOut = (i64, String, String, Option<String>, Option<i64>);

/// 第三方主后端是否对这一类来信自动回复（13、17）：只有用户来信、`send` 和 `ask`。
pub fn auto_reply_allowed(source: &str, kind: &str) -> bool {
    if source == AGENT {
        matches!(kind, "send" | "ask")
    } else {
        !source.starts_with("system.")
    }
}

/// 一对实例的固定顺序。
fn pair<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a <= b { (a, b) } else { (b, a) }
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        "消息不能超过 64 KB",
    )
}

pub(crate) struct Written {
    pub seqs: Vec<(String, i64)>,
    pub paused: Option<i64>,
    pub delivered: Delivered,
}

/// 未恢复的暂停。
fn active_pause(tx: &Conn, a: &str, b: &str) -> store::Result<Option<i64>> {
    let (a, b) = pair(a, b);
    Ok(tx
        .query_row(
            "SELECT id FROM peer_pauses WHERE instance_a=?1 AND instance_b=?2 AND resumed_at IS NULL
             ORDER BY id DESC LIMIT 1",
            params![a, b],
            |r| r.get(0),
        )
        .optional()?)
}

/// 这对实例在 `max(一小时前, 最近一次恢复)` 之后双向的 send、reply、ask 条数。补投的消息
/// 保留原发送时间，早于恢复时间，因此不计入。
fn recent_count(tx: &Conn, a: &str, b: &str) -> store::Result<i64> {
    let (x, y) = pair(a, b);
    let hour_ago = (Utc::now() - Duration::hours(1))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let resumed: Option<String> = tx
        .query_row(
            "SELECT MAX(resumed_at) FROM peer_pauses WHERE instance_a=?1 AND instance_b=?2",
            params![x, y],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let since = match resumed {
        Some(r) if r > hour_ago => r,
        _ => hour_ago,
    };
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM outbox
         WHERE ((instance_id=?1 AND target_instance=?2) OR (instance_id=?2 AND target_instance=?1))
           AND kind IN ('send','reply','ask') AND status <> 'held' AND at >= ?3",
        params![a, b, since],
        |r| r.get(0),
    )?)
}

/// 把一条出站记录写成接收方的入站事件和会话记录，返回 (事件序号, 会话序号)。
fn deliver_in(tx: &Conn, out_id: i64) -> store::Result<(String, i64, i64)> {
    let (from, target, kind, reply_to, body, at, key): (
        String,
        String,
        String,
        Option<i64>,
        String,
        String,
        String,
    ) = tx.query_row(
        "SELECT instance_id, target_instance, kind, reply_to, body, at, idem_key
         FROM outbox WHERE id=?1",
        [out_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;
    let name: String = tx.query_row("SELECT name FROM instances WHERE id=?1", [&from], |r| {
        r.get(0)
    })?;
    let ts = now();
    let wake = kind != "progress";
    let event_seq: i64 = tx.query_row(
        "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING seq",
        params![target, AGENT, format!("{from}:{key}"), body, from, ts, wake],
        |r| r.get(0),
    )?;
    // 回复类消息：接收方当初发出的那条消息，在接收方自己的出站编号。
    let reply_ref: Option<i64> = match reply_to {
        Some(seq) if kind != "send" => tx
            .query_row(
                "SELECT id FROM outbox WHERE instance_id=?1 AND target_instance=?2
                   AND target_seq=?3",
                params![target, from, seq],
                |r| r.get(0),
            )
            .optional()?,
        _ => None,
    };
    let message_id = format!("m{event_seq}");
    let payload = json!({
        "message_id": message_id,
        "event_seq": event_seq,
        "source": AGENT,
        "from": format!("{name}@{from}"),
        "body": body,
        "sender_instance": from,
        "kind": kind,
        "ref": format!("r{out_id}"),
        "reply_ref": reply_ref.map(|r| format!("r{r}")),
        "sent_at": at,
    });
    let seq = insert_timeline(tx, &target, "message.in", &ts, &payload)?;
    tx.execute(
        "UPDATE outbox SET target_seq=?2, status='delivered' WHERE id=?1",
        params![out_id, event_seq],
    )?;
    Ok((target, seq, event_seq))
}

/// 在调用方的事务里写一条实例间消息（17）：发送方出站记录、对方入站事件（未暂停时）。
/// `request_id` 为自动回复对应的本地请求（13）。提交后调用 [`after_deliver`]。
pub(crate) fn deliver_tx(
    tx: &Conn,
    m: &Outgoing<'_>,
    limit: i64,
    request_id: Option<i64>,
) -> ApiResult<Written> {
    if !matches!(m.kind, "send" | "reply" | "progress" | "ask") {
        return Err(ApiError::bad_request("invalid_field", "未知的消息类型"));
    }
    let digest = store::request_digest(&json!({
        "target": m.target, "kind": m.kind, "reply_to": m.reply_to, "body": m.body,
    }));
    // 1. 同一发送实例同一键：返回原结果，或冲突。
    let prev: Option<PrevOut> = tx
        .query_row(
            "SELECT id, status, COALESCE(target_instance,''), digest, target_seq
             FROM outbox WHERE instance_id=?1 AND idem_key=?2",
            params![m.from, m.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    if let Some((id, status, target, d, tseq)) = prev {
        if d.as_deref() != Some(digest.as_str()) {
            return Err(ApiError::conflict(
                "idempotency_conflict",
                "同一个幂等键已用于另一条消息，请换一个键",
            )
            .with(json!({"out_id": format!("r{id}")})));
        }
        return Ok(Written {
            seqs: vec![],
            paused: None,
            delivered: Delivered {
                out_id: format!("r{id}"),
                status,
                target,
                message_id: tseq.map(|s| format!("m{s}")),
                duplicate: true,
            },
        });
    }
    // 2. 目标与正文。
    let target: Option<(bool, String)> = tx
        .query_row(
            "SELECT archived, name FROM instances WHERE id=?1",
            [m.target],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match target {
        None => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("实例 {} 不存在", m.target),
            ));
        }
        Some((true, _)) => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "archived",
                format!("实例 {} 已归档", m.target),
            ));
        }
        _ => {}
    }
    if m.target == m.from {
        return Err(ApiError::bad_request("self_message", "不能给自己发消息"));
    }
    if m.body.trim().is_empty() {
        return Err(ApiError::bad_request("empty", "消息正文为空"));
    }
    if m.body.len() > MAX_MESSAGE {
        return Err(too_large());
    }
    // 3. 暂停。
    let mut paused = None;
    let mut held = active_pause(tx, m.from, m.target)?.is_some();
    if !held && limit > 0 && m.kind != "progress" {
        let n = recent_count(tx, m.from, m.target)?;
        if n >= limit {
            let (a, b) = pair(m.from, m.target);
            let pause_id: i64 = tx.query_row(
                "INSERT INTO peer_pauses (instance_a, instance_b, paused_at)
                 VALUES (?1, ?2, ?3) RETURNING id",
                params![a, b, now()],
                |r| r.get(0),
            )?;
            crate::admin::push::queue_event(
                tx,
                &format!("peer-pause:{pause_id}"),
                Some(m.from),
                "peer_paused",
            )?;
            held = true;
            paused = Some(n);
        }
    }
    // 4. 发送方的出站记录。
    let ts = now();
    let route = format!("agent:{}", m.target);
    let status = if held { "held" } else { "queued" };
    let id: i64 = tx.query_row(
        "INSERT INTO outbox (instance_id, kind, reply_to, route, body, status, at,
           target_instance, idem_key, digest, request_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING id",
        params![
            m.from, m.kind, m.reply_to, route, m.body, status, ts, m.target, m.key, digest,
            request_id
        ],
        |r| r.get(0),
    )?;
    let out_id = format!("r{id}");
    let mut payload = json!({
        "out_id": out_id,
        "kind": m.kind,
        "reply_to": m.reply_to.map(|s| format!("m{s}")),
        "route": route,
        "target_instance": m.target,
        "body": m.body,
        "held": held,
    });
    if let Some(r) = request_id {
        payload["auto"] = json!(true);
        payload["request_id"] = json!(r);
    }
    let out_seq = insert_timeline(tx, m.from, "message.out", &ts, &payload)?;
    tx.execute(
        "UPDATE outbox SET timeline_seq=?2 WHERE id=?1",
        params![id, out_seq],
    )?;
    let mut seqs = vec![(m.from.to_string(), out_seq)];
    // 5. 接收方的入站事件。
    let mut message_id = None;
    if !held {
        let (t, seq, ev) = deliver_in(tx, id)?;
        seqs.push((t, seq));
        message_id = Some(format!("m{ev}"));
    }
    Ok(Written {
        seqs,
        paused,
        delivered: Delivered {
            out_id,
            status: if held { "held" } else { "delivered" }.into(),
            target: m.target.to_string(),
            message_id,
            duplicate: false,
        },
    })
}

/// 提交后：通知双方，达到上限时写暂停通知。
pub(crate) fn after_deliver(store: &store::Store, from: &str, target: &str, w: &Written) {
    for (instance, seq) in &w.seqs {
        store.notify(Notice::Item {
            instance: instance.clone(),
            seq: *seq,
        });
    }
    if let Some(n) = w.paused {
        pause_notices(store, from, target, n);
    }
}

fn label_of(store: &store::Store, id: &str) -> String {
    store
        .get_instance(id)
        .map(|i| super::events::label(&i))
        .unwrap_or_else(|_| id.to_string())
}

fn pause_notices(store: &store::Store, a: &str, b: &str, n: i64) {
    let (x, y) = pair(a, b);
    let text = format!(
        "messages between {} and {} paused: {n} messages in the last hour",
        label_of(store, x),
        label_of(store, y)
    );
    store.notice_to(x, None, &text, true);
    store.notice_to(y, None, &text, true);
    if let Ok(Some(mgr)) = store.manager_instance()
        && mgr != x
        && mgr != y
    {
        store.notice_to(&mgr, None, &text, true);
    }
}

impl Control {
    /// 发出一条实例间消息。
    pub fn deliver(&self, m: &Outgoing<'_>) -> ApiResult<Delivered> {
        let limit = self.config().messages.peer_per_hour as i64;
        let w = {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            let w = deliver_tx(&tx, m, limit, None)?;
            if !w.delivered.duplicate {
                tx.commit()?;
            }
            w
        };
        after_deliver(&self.store, m.from, m.target, &w);
        Ok(w.delivered)
    }

    /// `agent send`：发给其他实例。
    pub fn send(&self, from: &str, target: &str, body: &str, key: &str) -> ApiResult<Delivered> {
        super::valid_key(key)?;
        self.deliver(&Outgoing {
            from,
            target,
            kind: "send",
            reply_to: None,
            body,
            key,
        })
    }

    /// `agent peers`：其他未归档实例。
    pub fn peers(&self, me: &str) -> ApiResult<Vec<Value>> {
        let all = self.store.list_instances(false)?;
        Ok(all
            .iter()
            .filter(|i| i.id != me && !i.archived)
            .map(|i| {
                json!({
                    "id": i.id,
                    "name": i.name,
                    "state": i.state,
                    "description": i.description,
                    "node_id": i.node_id,
                    // 固定地址（20）；离线实例不启用地址。
                    "address": (i.runtime_applied.network == crate::store::Network::Lan)
                        .then(|| i.address.clone())
                        .flatten(),
                    "lan_address": self.life.sup.stats(&i.id).and_then(|s| s.lan_address),
                })
            })
            .collect())
    }

    /// 被暂停的实例对。
    pub fn pauses(&self, actor: &Actor) -> ApiResult<Value> {
        self.authorize(actor)?;
        Ok(json!({"items": self.store.peer_pauses()?}))
    }

    /// 恢复一对实例之间的投递，按原发送顺序补投积压的消息。
    pub async fn resume(
        &self,
        actor: &Actor,
        a: &str,
        b: &str,
        key: Option<&str>,
    ) -> ApiResult<Value> {
        self.authorize(actor)?;
        let (x, y) = pair(a, b);
        let (x, y) = (x.to_string(), y.to_string());
        let by = actor.label();
        let v = self
            .once(
                actor,
                key,
                None,
                "peers.resume",
                json!({"a": x, "b": y}),
                || async { self.resume_pair(&x, &y, &by) },
            )
            .await?;
        self.audit(
            actor,
            "peers.resume",
            None,
            "success",
            json!({"a": x, "b": y, "flushed": v["flushed"], "key": key}),
        );
        Ok(v)
    }

    fn resume_pair(&self, a: &str, b: &str, by: &str) -> ApiResult<Value> {
        let (flushed, seqs) = {
            let mut conn = self.store.conn();
            let tx = conn.transaction()?;
            let Some(id) = active_pause(&tx, a, b)? else {
                return Err(ApiError::conflict("not_paused", "这两个实例之间没有暂停"));
            };
            tx.execute(
                "UPDATE peer_pauses SET resumed_at=?2, resumed_by=?3 WHERE id=?1",
                params![id, now(), by],
            )?;
            let held: Vec<i64> = {
                let st = tx.prepare(
                    "SELECT id FROM outbox WHERE status='held'
                       AND ((instance_id=?1 AND target_instance=?2)
                         OR (instance_id=?2 AND target_instance=?1))
                     ORDER BY id",
                )?;
                st.query_map(params![a, b], |r| r.get(0))?
                    .collect::<Result<_, _>>()?
            };
            let mut seqs = Vec::new();
            for out in &held {
                let (t, seq, _) = deliver_in(&tx, *out)?;
                seqs.push((t, seq));
            }
            tx.commit()?;
            (held.len(), seqs)
        };
        for (instance, seq) in seqs {
            self.store.notify(Notice::Item { instance, seq });
        }
        Ok(json!({"a": a, "b": b, "flushed": flushed}))
    }
}

impl store::Store {
    /// 未恢复的暂停，带两边的名称。
    pub fn peer_pauses(&self) -> store::Result<Vec<Value>> {
        let conn = self.conn();
        let st = conn.prepare(
            "SELECT p.id, p.instance_a, a.name, p.instance_b, b.name, p.paused_at
             FROM peer_pauses p JOIN instances a ON a.id=p.instance_a
               JOIN instances b ON b.id=p.instance_b
             WHERE p.resumed_at IS NULL ORDER BY p.id",
        )?;
        let rows = st
            .query_map((), |r| {
                Ok(json!({
                    "id": r.get::<i64>(0)?,
                    "a": r.get::<String>(1)?,
                    "a_name": r.get::<String>(2)?,
                    "b": r.get::<String>(3)?,
                    "b_name": r.get::<String>(4)?,
                    "paused_at": r.get::<String>(5)?,
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// `history` 中实例发出的消息（17）：`Reply r57 to m12 via console at HH:MM ...`、
/// `Send r58 to inst-… at HH:MM ...`。
pub fn render_out(payload: &Value, at: &str) -> String {
    let s = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    let at = DateTime::parse_from_rfc3339(at)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default();
    let kind = s("kind");
    let verb = match kind {
        "send" => "Send",
        "progress" => "Progress",
        "ask" => "Ask",
        _ => "Reply",
    };
    let head = if kind == "send" {
        format!(
            "{verb} {} to {} at {at} ...",
            s("out_id"),
            s("target_instance")
        )
    } else {
        let via = match s("route") {
            r if r.starts_with("agent:") => format!("agent {}", &r[6..]),
            r => r.to_string(),
        };
        format!(
            "{verb} {} to {} via {via} at {at} ...",
            s("out_id"),
            s("reply_to")
        )
    };
    let mut out = head;
    out.push('\n');
    if payload.get("held").is_some_and(|h| h == true) {
        out.push_str("[held]\n");
    }
    let body = crate::render::escape(s("body"));
    out.push_str(&body);
    if !body.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("EOF\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_reply_rules() {
        assert!(auto_reply_allowed("console", ""));
        assert!(auto_reply_allowed("telegram", ""));
        assert!(auto_reply_allowed(AGENT, "send"));
        assert!(auto_reply_allowed(AGENT, "ask"));
        assert!(!auto_reply_allowed(AGENT, "reply"));
        assert!(!auto_reply_allowed(AGENT, "progress"));
        assert!(!auto_reply_allowed("system.booted", ""));
    }
}
