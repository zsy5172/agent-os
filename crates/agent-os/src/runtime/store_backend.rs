//! Codex 后端的数据库操作（13）：账号、本地会话、请求、事件，以及结算与自动回复。
//! 见 docs/implementation/agent-backends.md 的“数据表”“L3 主后端循环”“L2 受管子会话”。
//! 每个写入在一个事务里完成，提交后广播通知。

use serde::Serialize;
use serde_json::{Value, json};

use crate::db::{self, Conn, OptionalExtension, Row, params};
use crate::manage::peers::{Outgoing, after_deliver, auto_reply_allowed, deliver_tx};
use crate::store::{
    AGENT, Notice, OutboundRow, Result, Store, StoreError, TimelineRow, insert_outbound,
    insert_system, insert_timeline,
};
use crate::util::now;

mod accounts;
mod events;
mod requests;
mod sessions;
mod settlement;

/// 只在实际进入 blocked 时排队通知；会话恢复后再次阻塞是新事件。
fn mark_backend_session_blocked(tx: &Conn, id: i64) -> Result<bool> {
    let backend: Option<String> = tx
        .query_row(
            "UPDATE backend_sessions SET status='blocked', updated_at=?2
         WHERE id=?1 AND status NOT IN ('blocked','closed','handed_off')
         RETURNING backend",
            params![id, now()],
            |r| r.get(0),
        )
        .optional()?;
    if backend.as_deref() == Some("codex") {
        let event_key = format!("codex-block:{id}:{}", crate::util::random_token(12));
        // 账号状态是全局通知，不受某个实例页前台停留影响。
        crate::admin::push::queue_event(tx, &event_key, None, "codex_blocked")?;
    }
    Ok(backend.is_some())
}

/// 每个会话保留的事件条数（自定）。
pub const EVENT_KEEP: i64 = 2000;
/// 请求的终态。
pub const TERMINAL: &[&str] = &["completed", "interrupted", "failed", "unknown"];

/// 回合中账号连接变过时的诊断（13 实现记录“结算”第 3 步）。
pub const CONN_CHANGED: &str =
    "派发后账号连接变过（app-server 或 Runtime 重启），回合被中断，结果无法核实";

/// 终态 `interrupted` 是否来自回合中的重启：Runtime 没为这个请求发过中断，派发时的
/// 连接标记与当前连接不同（没有标记的旧请求也算）。是则应记 `unknown`。
pub fn interrupted_by_restart(req: &BackendRequest, status: &str, conn_tag: &str) -> bool {
    status == "interrupted" && !req.interrupt_sent && req.conn_tag.as_deref() != Some(conn_tag)
}
/// 一批最多看多少条会话记录。
const BATCH_SCAN: i64 = 500;

pub fn is_terminal(phase: &str) -> bool {
    TERMINAL.contains(&phase)
}

#[derive(Debug, Clone, Serialize)]
pub struct CodexAccount {
    pub id: String,
    pub uid: i64,
    pub name: String,
    pub method: String,
    pub api_key_connection: Option<String>,
    pub status: String,
    pub identity: Option<Value>,
    pub diagnostic: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendSession {
    pub id: i64,
    pub instance_id: String,
    pub role: String,
    pub parent_session: Option<i64>,
    pub backend: String,
    pub backend_version: String,
    pub account: Option<String>,
    pub account_identity: Option<Value>,
    pub thread_id: Option<String>,
    pub cwd: String,
    pub status: String,
    pub epoch: i64,
    pub instructions_sha: Option<String>,
    pub handoff_summary: Option<String>,
    pub next_event: i64,
    pub created_at: String,
    pub updated_at: String,
}

impl BackendSession {
    pub fn label(&self) -> String {
        format!("s{}", self.id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendRequest {
    pub id: i64,
    pub session_id: i64,
    pub instance_id: String,
    pub epoch: i64,
    pub decision: i64,
    pub kind: String,
    pub batch: Vec<i64>,
    pub upto: Option<i64>,
    pub input: Option<String>,
    pub auto_reply_to: Option<i64>,
    pub route: Option<String>,
    pub client_id: String,
    pub turn_id: Option<String>,
    pub phase: String,
    pub final_answer: Option<String>,
    pub diagnostic: Option<String>,
    pub notified: bool,
    pub created_at: String,
    pub updated_at: String,
    /// 派发时账号连接的标记（`Conn::tag`），见实现记录的“结算”。
    pub conn_tag: Option<String>,
    /// Runtime 是否为这个请求发过 `turn/interrupt`。
    pub interrupt_sent: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendEvent {
    pub seq: i64,
    pub request_id: Option<i64>,
    pub kind: String,
    pub turn_id: Option<String>,
    pub item_id: Option<String>,
    pub content: Value,
    pub at: String,
}

pub struct NewSession<'a> {
    pub instance: &'a str,
    /// `main` 或 `sub`。
    pub role: &'a str,
    pub parent: Option<i64>,
    pub backend: &'a str,
    pub version: &'a str,
    pub account: Option<&'a str>,
    pub identity: Option<&'a Value>,
    pub cwd: &'a str,
    pub epoch: i64,
    pub instructions_sha: Option<&'a str>,
    pub handoff_summary: Option<&'a str>,
}

/// L3 的一批：交付位置之后、到第二条有资格的来信之前的会话记录。
#[derive(Debug, Clone)]
pub struct TurnBatch {
    /// 交给后端的记录（来信、系统事件、作业事件）。
    pub rows: Vec<TimelineRow>,
    /// 计算本批时的交付位置。
    pub from: i64,
    pub upto: i64,
    /// 自动回复目标：入站事件序号和原路由。
    pub target: Option<(i64, String)>,
}

impl TurnBatch {
    pub fn seqs(&self) -> Vec<i64> {
        self.rows.iter().map(|r| r.seq).collect()
    }
}

/// 写入一条 L3 请求的条件与内容，见 [`Store::queue_turn`]。
pub struct QueueTurn<'a> {
    pub instance: &'a str,
    pub session: i64,
    pub epoch: i64,
    pub decision: i64,
    pub batch: &'a TurnBatch,
    pub input: &'a str,
}

/// 一条追加（`turn/steer`），见 [`Store::record_steer`]。
pub struct QueueSteer<'a> {
    pub instance: &'a str,
    pub session: i64,
    pub epoch: i64,
    pub decision: i64,
    /// 计算时的交付位置。
    pub from: i64,
    pub row: &'a TimelineRow,
    pub event_seq: i64,
    pub route: &'a str,
    pub input: &'a str,
}

/// 一条回合终态，见 [`Store::settle`]。
#[derive(Debug, Clone, Default)]
pub struct Settle {
    pub request_id: i64,
    /// `completed`、`interrupted`、`failed`、`unknown`。
    pub phase: String,
    pub turn_id: Option<String>,
    /// 该回合 `phase` 为 `final_answer` 的 `agentMessage` 正文（按项 ID 合并后）。
    pub final_answers: Vec<String>,
    pub diagnostic: Option<String>,
    /// 派发后本环境断开过：结果无法核实，记 `unknown`。
    pub disconnected: bool,
    /// 实例间消息每小时上限（`[messages] peer_per_hour`）。
    pub peer_limit: i64,
}

/// 结算的结果。
#[derive(Debug, Clone)]
pub struct Settled {
    pub request: BackendRequest,
    /// 写出的自动回复编号。
    pub out_id: Option<String>,
    /// 不投递的原因（投递时为空）。
    pub reason: Option<String>,
}

/// 一批里的一条记录交给后端时是否需要渲染：原生循环自己的脚本、观察、生成，出站记录
/// 和本后端的回合记录都不交给 Codex。
pub fn deliverable(kind: &str) -> bool {
    matches!(kind, "message.in" | "system" | "job")
}

/// 来信的自动回复资格与原路由。
fn eligible(row: &TimelineRow) -> Option<(i64, String)> {
    if row.kind != "message.in" {
        return None;
    }
    let p = &row.payload;
    let source = p["source"].as_str().unwrap_or("");
    let kind = p["kind"].as_str().unwrap_or("");
    if !auto_reply_allowed(source, kind) {
        return None;
    }
    let event_seq = p["event_seq"].as_i64()?;
    let route = if source == AGENT {
        format!("agent:{}", p["sender_instance"].as_str()?)
    } else {
        source.to_string()
    };
    Some((event_seq, route))
}

/// 来信能否作为追加交给进行中的回合：有资格、不来自其他实例，且与当前目标同源同发送方。
pub fn steerable(row: &TimelineRow, target_route: &str, target_from: &str) -> bool {
    let p = &row.payload;
    eligible(row).is_some()
        && p["source"].as_str() != Some(AGENT)
        && p["source"].as_str() == Some(target_route)
        && p["from"].as_str() == Some(target_from)
}

fn row_to_account(r: &Row) -> db::Result<CodexAccount> {
    let identity: Option<String> = r.get(6)?;
    Ok(CodexAccount {
        id: r.get(0)?,
        uid: r.get(1)?,
        name: r.get(2)?,
        method: r.get(3)?,
        api_key_connection: r.get(4)?,
        status: r.get(5)?,
        identity: identity.and_then(|s| serde_json::from_str(&s).ok()),
        diagnostic: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

const ACCOUNT_COLS: &str = "id, uid, name, method, api_key_connection, status, identity, \
                            diagnostic, created_at, updated_at";

const SESSION_COLS: &str = "id, instance_id, role, parent_session, backend, backend_version, \
     account, account_identity, thread_id, cwd, status, epoch, instructions_sha, \
     handoff_summary, next_event, created_at, updated_at";

fn row_to_session(r: &Row) -> db::Result<BackendSession> {
    let identity: Option<String> = r.get(7)?;
    Ok(BackendSession {
        id: r.get(0)?,
        instance_id: r.get(1)?,
        role: r.get(2)?,
        parent_session: r.get(3)?,
        backend: r.get(4)?,
        backend_version: r.get(5)?,
        account: r.get(6)?,
        account_identity: identity.and_then(|s| serde_json::from_str(&s).ok()),
        thread_id: r.get(8)?,
        cwd: r.get(9)?,
        status: r.get(10)?,
        epoch: r.get(11)?,
        instructions_sha: r.get(12)?,
        handoff_summary: r.get(13)?,
        next_event: r.get(14)?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}

const REQUEST_COLS: &str = "id, session_id, instance_id, epoch, decision, kind, batch, upto, \
     input, auto_reply_to, route, client_id, turn_id, phase, final_answer, diagnostic, \
     notified, created_at, updated_at, conn_tag, interrupt_sent";

fn row_to_request(r: &Row) -> db::Result<BackendRequest> {
    let batch: String = r.get(6)?;
    Ok(BackendRequest {
        id: r.get(0)?,
        session_id: r.get(1)?,
        instance_id: r.get(2)?,
        epoch: r.get(3)?,
        decision: r.get(4)?,
        kind: r.get(5)?,
        batch: serde_json::from_str(&batch).unwrap_or_default(),
        upto: r.get(7)?,
        input: r.get(8)?,
        auto_reply_to: r.get(9)?,
        route: r.get(10)?,
        client_id: r.get(11)?,
        turn_id: r.get(12)?,
        phase: r.get(13)?,
        final_answer: r.get(14)?,
        diagnostic: r.get(15)?,
        notified: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
        conn_tag: r.get(19)?,
        interrupt_sent: r.get(20)?,
    })
}

fn load_request(tx: &Conn, id: i64) -> Result<BackendRequest> {
    tx.query_row(
        &format!("SELECT {REQUEST_COLS} FROM backend_requests WHERE id=?1"),
        [id],
        row_to_request,
    )
    .optional()?
    .ok_or(StoreError::NotFound)
}

fn load_session(tx: &Conn, id: i64) -> Result<BackendSession> {
    tx.query_row(
        &format!("SELECT {SESSION_COLS} FROM backend_sessions WHERE id=?1"),
        [id],
        row_to_session,
    )
    .optional()?
    .ok_or(StoreError::NotFound)
}

/// 新请求：先插入，再按 ID 写客户端消息 ID `<实例 ID>:r<请求 ID>`。
#[allow(clippy::too_many_arguments)]
fn insert_request(
    tx: &Conn,
    session: i64,
    instance: &str,
    epoch: i64,
    decision: i64,
    kind: &str,
    batch: &[i64],
    upto: Option<i64>,
    input: Option<&str>,
    target: Option<(i64, &str)>,
    phase: &str,
) -> Result<i64> {
    let ts = now();
    let id: i64 = tx.query_row(
        "INSERT INTO backend_requests (session_id, instance_id, epoch, decision, kind, batch,
           upto, input, auto_reply_to, route, client_id, phase, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13) RETURNING id",
        params![
            session,
            instance,
            epoch,
            decision,
            kind,
            serde_json::to_string(batch)?,
            upto,
            input,
            target.map(|t| t.0),
            target.map(|t| t.1),
            crate::util::random_id("pending-"),
            phase,
            ts
        ],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE backend_requests SET client_id=?2 WHERE id=?1",
        params![id, format!("{instance}:r{id}")],
    )?;
    Ok(id)
}

/// 在会话里追加一条事件，返回本地事件序号。只保留最近 [`EVENT_KEEP`] 条。
pub(crate) fn insert_event(
    tx: &Conn,
    session: i64,
    request: Option<i64>,
    kind: &str,
    turn: Option<&str>,
    item: Option<&str>,
    content: &Value,
) -> Result<i64> {
    let seq: i64 = tx.query_row(
        "UPDATE backend_sessions SET next_event = next_event + 1 WHERE id=?1
         RETURNING next_event",
        [session],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO backend_events (session_id, seq, request_id, kind, turn_id, item_id,
           content, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session,
            seq,
            request,
            kind,
            turn,
            item,
            content.to_string(),
            now()
        ],
    )?;
    tx.execute(
        "DELETE FROM backend_events WHERE session_id=?1 AND seq<=?2",
        params![session, seq - EVENT_KEEP],
    )?;
    Ok(seq)
}

fn first_line(s: &str) -> String {
    let l = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = l.chars().take(200).collect();
    if l.chars().count() > 200 {
        out.push('…');
    }
    out
}

impl Store {
    pub(crate) fn notify_items(&self, seqs: &[(String, i64)]) {
        for (instance, seq) in seqs {
            self.notify(Notice::Item {
                instance: instance.clone(),
                seq: *seq,
            });
        }
    }
}

/// [`handoff_tx`] 的结果。
pub(crate) struct Handoff {
    pub summary: String,
    /// 交接系统事件的记录序号，事务提交后用来通知。
    pub seq: i64,
    /// 改为 `closed` 的 L2 会话。
    pub closed: Vec<i64>,
}

/// 交接（见实现文档“交接”第 3 步），在调用方的事务里执行：当前主会话改为
/// `handed_off`，清空主会话，递增决策代号，写一条交给模型、唤醒的系统事件 `handoff`
/// （正文是交接摘要）。当前主会话有未结算的请求时返回 `Conflict("handoff_pending")`。
/// `close_account` 给出时，实例用该账号的 L2 会话改为 `closed`。
pub(crate) fn handoff_tx(
    tx: &Conn,
    instance: &str,
    from_backend: &str,
    reason: &str,
    close_account: Option<&str>,
) -> Result<Handoff> {
    let main: Option<i64> = tx
        .query_row(
            "SELECT main_session FROM instances WHERE id=?1",
            [instance],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)?;
    let old = match main {
        Some(id) => Some(load_session(tx, id)?),
        None => None,
    };
    if let Some(o) = &old {
        let open: i64 = tx.query_row(
            "SELECT COUNT(*) FROM backend_requests WHERE session_id=?1
               AND phase IN ('pending','submitted','running')",
            [o.id],
            |r| r.get(0),
        )?;
        if open > 0 {
            return Err(StoreError::Conflict("handoff_pending".into()));
        }
    }
    let mut lines = vec![match &old {
        Some(o) => format!(
            "handoff ({reason}): previous backend {from_backend}, session {}, thread {}",
            o.label(),
            o.thread_id.as_deref().unwrap_or("none")
        ),
        None => format!("handoff ({reason}): previous backend {from_backend}"),
    }];
    let recent: Vec<(String, String)> = tx
        .prepare(
            "SELECT type, payload FROM timeline WHERE instance_id=?1
               AND type IN ('message.in','message.out') ORDER BY seq DESC LIMIT 10",
        )?
        .query_map([instance], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<db::Result<_>>()?;
    if !recent.is_empty() {
        lines.push("recent messages:".into());
        for (kind, payload) in recent.iter().rev() {
            let p: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let body = first_line(p["body"].as_str().unwrap_or(""));
            lines.push(if kind == "message.in" {
                format!(
                    "- in {} from {}@{}: {body}",
                    p["message_id"].as_str().unwrap_or(""),
                    p["from"].as_str().unwrap_or(""),
                    p["source"].as_str().unwrap_or("")
                )
            } else {
                format!(
                    "- out {} {} {}: {body}",
                    p["out_id"].as_str().unwrap_or(""),
                    p["kind"].as_str().unwrap_or(""),
                    p["reply_to"].as_str().unwrap_or("")
                )
            });
        }
    }
    if let Some(o) = &old {
        let unknown: Vec<i64> = tx
            .prepare(
                "SELECT id FROM backend_requests WHERE session_id=?1 AND phase='unknown'
                   AND kind='turn' ORDER BY id",
            )?
            .query_map([o.id], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        if !unknown.is_empty() {
            let ids: Vec<String> = unknown.iter().map(|i| format!("r{i}")).collect();
            lines.push(format!("requests with unknown outcome: {}", ids.join(", ")));
        }
        tx.execute(
            "UPDATE backend_sessions SET status='handed_off', updated_at=?2 WHERE id=?1",
            params![o.id, now()],
        )?;
    }
    let closed = match close_account {
        Some(acct) => close_account_subs_tx(tx, instance, acct)?,
        None => Vec::new(),
    };
    tx.execute(
        "UPDATE instances SET main_session=NULL, decision=decision+1 WHERE id=?1",
        [instance],
    )?;
    let summary = lines.join("\n");
    let seq = insert_system(
        tx,
        instance,
        &json!({"kind": "handoff", "text": summary}),
        true,
        true,
    )?;
    Ok(Handoff {
        summary,
        seq,
        closed,
    })
}

/// 实例用该账号、尚未结束的 L2 会话改为 `closed`（不跨账号恢复）。返回改动的会话；
/// 其中未结算的请求由子会话驱动中断并结算。
pub(crate) fn close_account_subs_tx(tx: &Conn, instance: &str, account: &str) -> Result<Vec<i64>> {
    let ids: Vec<i64> = tx
        .prepare(
            "SELECT id FROM backend_sessions WHERE instance_id=?1 AND role='sub' AND account=?2
               AND status NOT IN ('closed','handed_off')",
        )?
        .query_map(params![instance, account], |r| r.get(0))?
        .collect::<db::Result<_>>()?;
    for id in &ids {
        tx.execute(
            "UPDATE backend_sessions SET status='closed', updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Fixture, fixture};

    fn session(fx: &Fixture, role: &str, parent: Option<i64>) -> Result<BackendSession> {
        fx.store.create_backend_session(&NewSession {
            instance: &fx.id,
            role,
            parent,
            backend: "codex",
            version: "0.0.0-test",
            account: None,
            identity: None,
            cwd: "/root",
            epoch: fx.epoch,
            instructions_sha: None,
            handoff_summary: None,
        })
    }

    fn delivered(fx: &Fixture) -> i64 {
        fx.count("SELECT delivered_seq FROM instances WHERE id=?1")
    }

    fn decision(fx: &Fixture) -> i64 {
        fx.count("SELECT decision FROM instances WHERE id=?1")
    }

    /// 主会话里排入当前交付位置之后的一批。
    fn queue(fx: &Fixture, s: &BackendSession) -> (TurnBatch, BackendRequest) {
        let batch = fx
            .store
            .next_turn_batch(&fx.id, delivered(fx))
            .unwrap()
            .expect("batch");
        let req = fx
            .store
            .queue_turn(&QueueTurn {
                instance: &fx.id,
                session: s.id,
                epoch: fx.epoch,
                decision: decision(fx),
                batch: &batch,
                input: "rendered",
            })
            .unwrap()
            .expect("queued");
        (batch, req)
    }

    fn done(id: i64, answers: &[&str]) -> Settle {
        Settle {
            request_id: id,
            phase: "completed".into(),
            turn_id: Some("t1".into()),
            final_answers: answers.iter().map(|s| s.to_string()).collect(),
            peer_limit: 100,
            ..Default::default()
        }
    }

    #[test]
    fn accounts_take_uids_from_base_and_refuse_delete_in_use() {
        let fx = fixture();
        let a = fx
            .store
            .create_codex_account("a", "A", "chatgpt", None, 61000, None)
            .unwrap();
        let b = fx
            .store
            .create_codex_account("b", "B", "api_key", Some("openai"), 61000, None)
            .unwrap();
        assert_eq!((a.uid, b.uid), (61000, 61001));
        // 目录还在的账号沿用原来的号；已被别的账号用着时另取。
        let uid = |id: &str, own: i64| {
            fx.store
                .create_codex_account(id, "C", "chatgpt", None, 61000, Some(own))
                .unwrap()
                .uid
        };
        assert_eq!((uid("c", 61007), uid("d", 61001)), (61007, 61008));
        fx.store.delete_codex_account("c").unwrap();
        fx.store.delete_codex_account("d").unwrap();
        assert_eq!(a.status, "logged_out");
        assert!(matches!(
            fx.store.create_codex_account("a", "A", "chatgpt", None, 61000, None),
            Err(StoreError::Conflict(c)) if c == "account_exists"
        ));
        fx.store
            .set_codex_account_status("a", "ready", Some(Some(&json!({"email": "x"}))), None)
            .unwrap();
        assert_eq!(
            fx.store.codex_account("a").unwrap().identity.unwrap()["email"],
            "x"
        );

        fx.store
            .conn()
            .execute(
                "UPDATE instances SET codex_account='a' WHERE id=?1",
                [&fx.id],
            )
            .unwrap();
        assert_eq!(
            fx.store.codex_account_users("a").unwrap(),
            vec![fx.id.clone()]
        );
        assert!(matches!(
            fx.store.delete_codex_account("a"),
            Err(StoreError::Conflict(c)) if c == "in_use"
        ));
        fx.store.delete_codex_account("b").unwrap();
        assert!(matches!(
            fx.store.codex_account("b"),
            Err(StoreError::NotFound)
        ));
        assert_eq!(fx.store.codex_accounts().unwrap().len(), 1);
    }

    #[test]
    fn one_main_session_per_instance() {
        let fx = fixture();
        let main = session(&fx, "main", None).unwrap();
        assert_eq!(
            fx.store.main_backend_session(&fx.id).unwrap().unwrap().id,
            main.id
        );
        assert!(matches!(
            session(&fx, "main", None),
            Err(StoreError::Conflict(c)) if c == "main_session"
        ));
        let sub = session(&fx, "sub", Some(main.id)).unwrap();
        assert!(
            fx.store
                .set_backend_session_status(sub.id, "running")
                .unwrap()
        );
        assert_eq!(fx.store.detach_sub_sessions(&fx.id).unwrap(), vec![sub.id]);
        fx.store
            .set_backend_session_status(sub.id, "closed")
            .unwrap();
        assert!(!fx.store.set_backend_session_status(sub.id, "idle").unwrap());
        assert_eq!(fx.store.backend_session(sub.id).unwrap().status, "closed");
    }

    #[test]
    fn handoff_waits_for_open_requests_then_switches() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let sub = session(&fx, "sub", Some(s.id)).unwrap();
        fx.store
            .conn()
            .execute(
                "UPDATE backend_sessions SET account='a' WHERE id=?1",
                [sub.id],
            )
            .unwrap();
        fx.message("e1", "第一行\n第二行");
        let (_, req) = queue(&fx, &s);
        assert!(matches!(
            fx.store.handoff_main(&fx.id, "codex", "account_changed", Some("a")),
            Err(StoreError::Conflict(c)) if c == "handoff_pending"
        ));
        fx.store
            .settle(&Settle {
                request_id: req.id,
                phase: "unknown".into(),
                peer_limit: 100,
                ..Default::default()
            })
            .unwrap();
        let d = decision(&fx);
        let text = fx
            .store
            .handoff_main(&fx.id, "codex", "account_changed", Some("a"))
            .unwrap();
        assert!(text.starts_with("handoff (account_changed): previous backend codex, session s"));
        assert!(text.contains("- in m"));
        assert!(text.contains("第一行"));
        assert!(!text.contains("第二行"));
        assert!(text.contains(&format!("requests with unknown outcome: r{}", req.id)));
        assert_eq!(decision(&fx), d + 1);
        assert!(fx.store.main_backend_session(&fx.id).unwrap().is_none());
        assert_eq!(fx.store.backend_session(s.id).unwrap().status, "handed_off");
        assert_eq!(fx.store.backend_session(sub.id).unwrap().status, "closed");
        assert_eq!(
            fx.store.last_handoff_summary(&fx.id).unwrap().as_deref(),
            Some(text.as_str())
        );
        // 交接摘要交给模型并唤醒。
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM events WHERE instance_id=?1 AND source='system.handoff' AND wake=1"),
            1
        );
    }

    #[test]
    fn batch_stops_before_second_message_and_queue_checks_position() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let m1 = fx.message("e1", "first");
        let m2 = fx.message("e2", "second");
        let before = delivered(&fx);
        let batch = fx.store.next_turn_batch(&fx.id, before).unwrap().unwrap();
        // 启动时的系统事件也在这一批里。
        assert_eq!(batch.seqs().last(), Some(&m1.timeline_seq));
        assert!(!batch.seqs().contains(&m2.timeline_seq));
        assert_eq!(batch.target, Some((m1.event_seq, "console".to_string())));
        assert!(batch.upto < m2.timeline_seq);

        let stale = TurnBatch {
            from: before - 1,
            ..batch.clone()
        };
        let dec = decision(&fx);
        let q = |b: &TurnBatch| {
            fx.store.queue_turn(&QueueTurn {
                instance: &fx.id,
                session: s.id,
                epoch: fx.epoch,
                decision: dec,
                batch: b,
                input: "rendered",
            })
        };
        assert!(q(&stale).unwrap().is_none());
        let req = q(&batch).unwrap().unwrap();
        assert_eq!(req.phase, "pending");
        assert_eq!(req.client_id, format!("{}:r{}", fx.id, req.id));
        assert_eq!(req.auto_reply_to, Some(m1.event_seq));
        assert_eq!(delivered(&fx), batch.upto);
        assert_eq!(fx.store.backend_session(s.id).unwrap().status, "running");
        // 同一批不能再排一次。
        assert!(q(&batch).unwrap().is_none());
        assert_eq!(fx.store.open_backend_requests(s.id).unwrap().len(), 1);

        let next = fx
            .store
            .next_turn_batch(&fx.id, delivered(&fx))
            .unwrap()
            .unwrap();
        assert_eq!(next.seqs(), vec![m2.timeline_seq]);
    }

    #[test]
    fn hidden_records_do_not_starve_a_turn_and_dispatch_is_single_use() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let after_boot = fx.store.latest_timeline_seq(&fx.id).unwrap();
        {
            let mut conn = fx.store.conn();
            let tx = conn.transaction().unwrap();
            for _ in 0..BATCH_SCAN {
                insert_timeline(&tx, &fx.id, "generation", &now(), &json!({})).unwrap();
            }
            tx.execute(
                "UPDATE instances SET delivered_seq=?2 WHERE id=?1",
                params![fx.id, after_boot],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let m = fx.message("e1", "first");
        let (batch, req) = queue(&fx, &s);
        assert_eq!(batch.seqs(), [m.timeline_seq]);
        fx.store
            .mark_dispatched(req.id, "first-connection")
            .unwrap();
        assert!(
            fx.store
                .mark_dispatched(req.id, "second-connection")
                .is_err()
        );
        let saved = fx.store.backend_request(req.id).unwrap();
        assert_eq!(saved.phase, "submitted");
        assert_eq!(saved.conn_tag.as_deref(), Some("first-connection"));
    }

    #[test]
    fn steer_merges_into_running_turn() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let m1 = fx.message("e1", "first");
        let m2 = fx.message("e2", "more");
        let (_, turn) = queue(&fx, &s);
        assert!(
            fx.store
                .mark_backend_request(turn.id, "running", Some("t1"))
                .unwrap()
        );

        let from = delivered(&fx);
        let next = fx.store.next_turn_batch(&fx.id, from).unwrap().unwrap();
        let row = &next.rows[0];
        assert!(steerable(row, "console", "admin"));
        assert!(!steerable(row, "console", "someone-else"));
        let steer = fx
            .store
            .record_steer(&QueueSteer {
                instance: &fx.id,
                session: s.id,
                epoch: fx.epoch,
                decision: decision(&fx),
                from,
                row,
                event_seq: m2.event_seq,
                route: "console",
                input: "more",
            })
            .unwrap()
            .unwrap();
        assert_eq!(steer.phase, "submitted");
        assert!(fx.store.merge_steer(steer.id, turn.id, "t1").unwrap());
        assert_eq!(delivered(&fx), m2.timeline_seq);
        let turn = fx.store.backend_request(turn.id).unwrap();
        assert!(turn.batch.ends_with(&[m1.timeline_seq, m2.timeline_seq]));
        assert_eq!(turn.upto, Some(m2.timeline_seq));
        assert_eq!(
            fx.store.backend_request(steer.id).unwrap().phase,
            "completed"
        );
        // 追加不算未结算的回合。
        assert_eq!(fx.store.open_backend_requests(s.id).unwrap().len(), 1);

        // 显式回复了追加的那条来信：最终回答仍发给目标来信。
        fx.store
            .record_outbound(&fx.id, "reply", &format!("m{}", m2.event_seq), "ok")
            .unwrap();
        let st = fx
            .store
            .settle(&done(turn.id, &["answer"]))
            .unwrap()
            .unwrap();
        assert_eq!(st.reason, None);
        let out = st.out_id.unwrap();
        let to: i64 = fx
            .store
            .conn()
            .query_row(
                "SELECT reply_to FROM outbox WHERE id=?1",
                [out[1..].parse::<i64>().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(to, m1.event_seq);
    }

    #[test]
    fn steer_refused_with_records_between_or_after_turn_ends() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        fx.message("e1", "first");
        fx.message("e2", "second");
        let m3 = fx.message("e3", "third");
        let (_, turn) = queue(&fx, &s);
        let from = delivered(&fx);
        let rows = fx
            .store
            .next_turn_batch(&fx.id, m3.timeline_seq - 1)
            .unwrap()
            .unwrap();
        let steer = |row: &TimelineRow, event_seq: i64, from: i64| {
            fx.store
                .record_steer(&QueueSteer {
                    instance: &fx.id,
                    session: s.id,
                    epoch: fx.epoch,
                    decision: decision(&fx),
                    from,
                    row,
                    event_seq,
                    route: "console",
                    input: "x",
                })
                .unwrap()
        };
        // 第二条还在队列里，第三条不能越过它。
        assert!(steer(&rows.rows[0], m3.event_seq, from).is_none());

        let next = fx.store.next_turn_batch(&fx.id, from).unwrap().unwrap();
        let st = steer(&next.rows[0], 0, from).unwrap();
        fx.store.settle(&done(turn.id, &["a"])).unwrap().unwrap();
        assert!(!fx.store.merge_steer(st.id, turn.id, "t1").unwrap());
        assert_eq!(fx.store.backend_request(st.id).unwrap().phase, "failed");
        assert_eq!(delivered(&fx), from);
    }

    #[test]
    fn settle_writes_one_auto_reply() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let m1 = fx.message("e1", "hello");
        let (_, turn) = queue(&fx, &s);
        let st = fx
            .store
            .settle(&done(turn.id, &["hi there"]))
            .unwrap()
            .unwrap();
        assert_eq!(st.reason, None);
        assert_eq!(st.request.phase, "completed");
        assert_eq!(st.request.final_answer.as_deref(), Some("hi there"));
        let out = st.out_id.unwrap();
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1 AND request_id IS NOT NULL"),
            1
        );
        let reply_to: i64 = fx
            .store
            .conn()
            .query_row(
                "SELECT reply_to FROM outbox WHERE instance_id=?1",
                [&fx.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reply_to, m1.event_seq);
        assert!(out.starts_with('r'));
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='backend.turn'"),
            1
        );
        assert_eq!(fx.store.backend_session(s.id).unwrap().status, "idle");
        // 终态先到为准。
        assert!(
            fx.store
                .settle(&done(turn.id, &["again"]))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1"),
            1
        );
    }

    #[test]
    fn settle_skips_auto_reply_when_not_applicable() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();

        // 已显式回复。
        let m = fx.message("e1", "q1");
        let (_, r) = queue(&fx, &s);
        fx.store
            .record_outbound(&fx.id, "reply", &format!("m{}", m.event_seq), "manual")
            .unwrap();
        let st = fx.store.settle(&done(r.id, &["auto"])).unwrap().unwrap();
        assert_eq!(st.reason.as_deref(), Some("explicit_reply"));

        // 决策代号变了。
        fx.message("e2", "q2");
        let (_, r) = queue(&fx, &s);
        fx.store.bump_decision(&fx.id).unwrap();
        let st = fx.store.settle(&done(r.id, &["auto"])).unwrap().unwrap();
        assert_eq!(st.reason.as_deref(), Some("decision_changed"));

        // 两条最终回答。
        fx.message("e3", "q3");
        let (_, r) = queue(&fx, &s);
        let st = fx.store.settle(&done(r.id, &["a", "b"])).unwrap().unwrap();
        assert_eq!(st.reason.as_deref(), Some("no_single_final_answer"));
        assert!(st.request.final_answer.is_none());
        assert!(st.request.diagnostic.unwrap().contains("2 条"));

        // 中断。
        fx.message("e4", "q4");
        let (_, r) = queue(&fx, &s);
        let st = fx
            .store
            .settle(&Settle {
                phase: "interrupted".into(),
                ..done(r.id, &[])
            })
            .unwrap()
            .unwrap();
        assert_eq!(st.reason.as_deref(), Some("interrupted"));

        assert_eq!(
            fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1"),
            1
        );
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='backend.turn'"),
            4
        );
    }

    #[test]
    fn disconnected_turn_is_unknown_and_wakes() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let m = fx.message("e1", "hello");
        let (_, r) = queue(&fx, &s);
        let systems =
            || fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='system'");
        let before = systems();
        let st = fx
            .store
            .settle(&Settle {
                disconnected: true,
                ..done(r.id, &["answer"])
            })
            .unwrap()
            .unwrap();
        assert_eq!(st.request.phase, "unknown");
        assert_eq!(st.reason.as_deref(), Some("unknown"));
        assert_eq!(systems(), before + 1);
        let text: String = fx
            .store
            .conn()
            .query_row(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='system'
                 ORDER BY seq DESC LIMIT 1",
                [&fx.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(text.contains(&format!("m{}", m.event_seq)));
        assert!(fx.store.has_wake_after(&fx.id, delivered(&fx)).unwrap());
    }

    #[test]
    fn sub_session_notifies_parent_once() {
        let fx = fixture();
        let main = session(&fx, "main", None).unwrap();
        let sub = session(&fx, "sub", Some(main.id)).unwrap();
        let r = fx
            .store
            .queue_sub_request(sub.id, fx.epoch, "do it")
            .unwrap();
        assert_eq!(r.kind, "turn");
        assert!(r.auto_reply_to.is_none());
        let systems =
            || fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='system'");
        let before = systems();
        let st = fx
            .store
            .settle(&done(r.id, &["result line\nmore"]))
            .unwrap()
            .unwrap();
        assert!(st.out_id.is_none());
        assert!(st.request.notified);
        assert_eq!(systems(), before + 1);
        assert!(fx.store.settle(&done(r.id, &["x"])).unwrap().is_none());
        assert_eq!(systems(), before + 1);
        let (events, _) = fx.store.backend_events(sub.id, None, 0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "completed");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='backend.turn'"),
            0
        );
    }

    #[test]
    fn events_keep_the_latest() {
        let fx = fixture();
        let s = session(&fx, "main", None).unwrap();
        let first = fx
            .store
            .append_backend_event(s.id, None, "item", None, None, &json!({"n": 1}))
            .unwrap();
        assert_eq!(first, 1);
        fx.store
            .conn()
            .execute(
                "UPDATE backend_sessions SET next_event=?2 WHERE id=?1",
                params![s.id, EVENT_KEEP + 5],
            )
            .unwrap();
        let last = fx
            .store
            .append_backend_event(s.id, None, "item", None, None, &json!({"n": 2}))
            .unwrap();
        let (events, oldest) = fx.store.backend_events(s.id, None, 0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, last);
        assert_eq!(oldest, Some(last));
    }
}
