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

    // ---- 账号 ----

    /// 新建账号。系统用户号为 `uid_base` 加序号：取已用的最大号加一，不小于 `uid_base`。
    pub fn create_codex_account(
        &self,
        id: &str,
        name: &str,
        method: &str,
        api_key_connection: Option<&str>,
        uid_base: i64,
    ) -> Result<CodexAccount> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let exists = tx
                .query_row("SELECT 1 FROM codex_accounts WHERE id=?1", [id], |_| Ok(()))
                .optional()?
                .is_some();
            if exists {
                return Err(StoreError::Conflict("account_exists".into()));
            }
            let max: Option<i64> =
                tx.query_row("SELECT MAX(uid) FROM codex_accounts", (), |r| r.get(0))?;
            let uid = max.map(|m| m + 1).unwrap_or(uid_base).max(uid_base);
            let ts = now();
            tx.execute(
                "INSERT INTO codex_accounts (id, uid, name, method, api_key_connection, status,
                   created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'logged_out', ?6, ?6)",
                params![id, uid, name, method, api_key_connection, ts],
            )?;
            tx.commit()?;
        }
        self.codex_account(id)
    }

    pub fn codex_account(&self, id: &str) -> Result<CodexAccount> {
        self.conn()
            .query_row(
                &format!("SELECT {ACCOUNT_COLS} FROM codex_accounts WHERE id=?1"),
                [id],
                row_to_account,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    pub fn codex_accounts(&self) -> Result<Vec<CodexAccount>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {ACCOUNT_COLS} FROM codex_accounts ORDER BY id"
            ))?
            .query_map((), row_to_account)?
            .collect::<db::Result<_>>()?)
    }

    /// 修改状态和诊断。`identity` 为 `Some` 时同时替换身份（`Some(None)` 清除）。
    pub fn set_codex_account_status(
        &self,
        id: &str,
        status: &str,
        identity: Option<Option<&Value>>,
        diagnostic: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        let n = match identity {
            Some(v) => conn.execute(
                "UPDATE codex_accounts SET status=?2, identity=?3, diagnostic=?4, updated_at=?5
                 WHERE id=?1",
                params![id, status, v.map(Value::to_string), diagnostic, now()],
            )?,
            None => conn.execute(
                "UPDATE codex_accounts SET status=?2, diagnostic=?3, updated_at=?4 WHERE id=?1",
                params![id, status, diagnostic, now()],
            )?,
        };
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 使用该账号的未归档实例。
    pub fn codex_account_users(&self, id: &str) -> Result<Vec<String>> {
        Ok(self
            .conn()
            .prepare("SELECT id FROM instances WHERE codex_account=?1 AND archived=0 ORDER BY id")?
            .query_map([id], |r| r.get(0))?
            .collect::<db::Result<_>>()?)
    }

    /// 删除账号。仍被未归档实例引用时返回 `Conflict("in_use")`；已归档实例上的引用清空
    /// （自定）。
    pub fn delete_codex_account(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let used = tx
            .query_row(
                "SELECT 1 FROM instances WHERE codex_account=?1 AND archived=0 LIMIT 1",
                [id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if used {
            return Err(StoreError::Conflict("in_use".into()));
        }
        tx.execute(
            "UPDATE instances SET codex_account=NULL WHERE codex_account=?1",
            [id],
        )?;
        let n = tx.execute("DELETE FROM codex_accounts WHERE id=?1", [id])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        tx.commit()?;
        Ok(())
    }

    // ---- 会话 ----

    /// 新建本地会话。角色为 `main` 时同一事务设为实例的主会话；实例已有主会话时返回
    /// `Conflict("main_session")`。
    pub fn create_backend_session(&self, s: &NewSession<'_>) -> Result<BackendSession> {
        let id = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if s.role == "main" {
                let cur: Option<Option<i64>> = tx
                    .query_row(
                        "SELECT main_session FROM instances WHERE id=?1",
                        [s.instance],
                        |r| r.get(0),
                    )
                    .optional()?;
                match cur {
                    None => return Err(StoreError::NotFound),
                    Some(Some(_)) => return Err(StoreError::Conflict("main_session".into())),
                    Some(None) => {}
                }
            }
            let ts = now();
            let id: i64 = tx.query_row(
                "INSERT INTO backend_sessions (instance_id, role, parent_session, backend,
                   backend_version, account, account_identity, cwd, status, epoch,
                   instructions_sha, handoff_summary, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'idle', ?9, ?10, ?11, ?12, ?12)
                 RETURNING id",
                params![
                    s.instance,
                    s.role,
                    s.parent,
                    s.backend,
                    s.version,
                    s.account,
                    s.identity.map(Value::to_string),
                    s.cwd,
                    s.epoch,
                    s.instructions_sha,
                    s.handoff_summary,
                    ts
                ],
                |r| r.get(0),
            )?;
            if s.role == "main" {
                tx.execute(
                    "UPDATE instances SET main_session=?2 WHERE id=?1",
                    params![s.instance, id],
                )?;
            }
            tx.commit()?;
            id
        };
        self.backend_session(id)
    }

    pub fn backend_session(&self, id: i64) -> Result<BackendSession> {
        load_session(&self.conn(), id)
    }

    pub fn backend_sessions(&self, instance: &str) -> Result<Vec<BackendSession>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {SESSION_COLS} FROM backend_sessions WHERE instance_id=?1 ORDER BY id"
            ))?
            .query_map([instance], row_to_session)?
            .collect::<db::Result<_>>()?)
    }

    /// 实例当前的主会话。
    pub fn main_backend_session(&self, instance: &str) -> Result<Option<BackendSession>> {
        let conn = self.conn();
        let id: Option<i64> = conn
            .query_row(
                "SELECT main_session FROM instances WHERE id=?1",
                [instance],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match id {
            Some(id) => Ok(Some(load_session(&conn, id)?)),
            None => Ok(None),
        }
    }

    /// 绑定完成：记下线程、代次、账号身份和开发者说明摘要。
    pub fn bind_backend_session(
        &self,
        id: i64,
        thread_id: &str,
        epoch: i64,
        identity: Option<&Value>,
        instructions_sha: Option<&str>,
    ) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE backend_sessions SET thread_id=?2, epoch=?3,
               account_identity=COALESCE(?4, account_identity),
               instructions_sha=COALESCE(?5, instructions_sha), updated_at=?6
             WHERE id=?1",
            params![
                id,
                thread_id,
                epoch,
                identity.map(Value::to_string),
                instructions_sha,
                now()
            ],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 修改会话状态。已 `closed` 或 `handed_off` 的会话不再改变，返回是否修改。
    pub fn set_backend_session_status(&self, id: i64, status: &str) -> Result<bool> {
        if status == "blocked" {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let changed = mark_backend_session_blocked(&tx, id)?;
            tx.commit()?;
            return Ok(changed);
        }
        Ok(self.conn().execute(
            "UPDATE backend_sessions SET status=?2, updated_at=?3
             WHERE id=?1 AND status NOT IN ('closed','handed_off')",
            params![id, status, now()],
        )? == 1)
    }

    /// 实例的 L2 子会话改为 `detached`（换代、停机）。返回改动的会话。
    pub fn detach_sub_sessions(&self, instance: &str) -> Result<Vec<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ids: Vec<i64> = tx
            .prepare(
                "SELECT id FROM backend_sessions WHERE instance_id=?1 AND role='sub'
                   AND status IN ('idle','running','blocked')",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for id in &ids {
            tx.execute(
                "UPDATE backend_sessions SET status='detached', updated_at=?2 WHERE id=?1",
                params![id, now()],
            )?;
        }
        tx.commit()?;
        Ok(ids)
    }

    /// 账号的 app-server 退出或登录失效：使用该账号、尚未结束的会话改为 `blocked`。
    /// 返回改动的会话。
    pub fn block_account_sessions(&self, account: &str) -> Result<Vec<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ids: Vec<i64> = tx
            .prepare(
                "SELECT id FROM backend_sessions WHERE account=?1 AND status IN ('idle','running')",
            )?
            .query_map([account], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        for id in &ids {
            mark_backend_session_blocked(&tx, *id)?;
        }
        tx.commit()?;
        Ok(ids)
    }

    /// 交接（见实现文档“交接”第 3 步），在自己的事务里执行 [`handoff_tx`]。返回交接摘要。
    pub fn handoff_main(
        &self,
        instance: &str,
        from_backend: &str,
        reason: &str,
        close_account: Option<&str>,
    ) -> Result<String> {
        let h = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let h = handoff_tx(&tx, instance, from_backend, reason, close_account)?;
            tx.commit()?;
            h
        };
        self.notify_items(&[(instance.to_string(), h.seq)]);
        Ok(h.summary)
    }

    /// 需要驱动的子会话（服务启动时为它们启动驱动）：未结束的，以及已关闭但还有
    /// 未结算请求的（交接时关闭）。
    pub fn live_sub_sessions(&self) -> Result<Vec<i64>> {
        Ok(self
            .conn()
            .prepare(
                "SELECT id FROM backend_sessions s WHERE role='sub'
                   AND (status IN ('idle','running','closing')
                     OR (status IN ('closed','handed_off') AND EXISTS (
                       SELECT 1 FROM backend_requests r WHERE r.session_id=s.id
                         AND r.kind='turn' AND r.phase IN ('pending','submitted','running'))))
                 ORDER BY id",
            )?
            .query_map((), |r| r.get(0))?
            .collect::<db::Result<_>>()?)
    }

    /// `agent backend resume`：子会话改到当前代次，等驱动重新绑定。
    pub fn rebind_sub_session(&self, id: i64, epoch: i64) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE backend_sessions SET status='idle', epoch=?2, updated_at=?3
             WHERE id=?1 AND role='sub' AND status NOT IN ('closed','closing','handed_off')",
            params![id, epoch, now()],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// 最近一次交接写下的摘要（新主会话保存，供管理端查看）。
    pub fn last_handoff_summary(&self, instance: &str) -> Result<Option<String>> {
        let rows: Vec<String> = self
            .conn()
            .prepare(
                "SELECT payload FROM timeline WHERE instance_id=?1 AND type='system'
                   ORDER BY seq DESC LIMIT 200",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        Ok(rows.iter().find_map(|p| {
            let v: Value = serde_json::from_str(p).ok()?;
            (v["kind"] == "handoff")
                .then(|| v["text"].as_str().map(str::to_string))
                .flatten()
        }))
    }

    // ---- 请求 ----

    pub fn backend_request(&self, id: i64) -> Result<BackendRequest> {
        load_request(&self.conn(), id)
    }

    pub fn backend_request_by_client(&self, client_id: &str) -> Result<Option<BackendRequest>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {REQUEST_COLS} FROM backend_requests WHERE client_id=?1"),
                [client_id],
                row_to_request,
            )
            .optional()?)
    }

    /// 会话里尚未结算的请求（`pending`、`submitted`、`running`），按 ID 排列。追加
    /// （`steer`）的请求不在内。
    pub fn open_backend_requests(&self, session: i64) -> Result<Vec<BackendRequest>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {REQUEST_COLS} FROM backend_requests
                 WHERE session_id=?1 AND kind='turn' AND phase IN ('pending','submitted','running')
                 ORDER BY id"
            ))?
            .query_map([session], row_to_request)?
            .collect::<db::Result<_>>()?)
    }

    /// 会话最近的请求，新的在前。
    pub fn recent_backend_requests(&self, session: i64, limit: i64) -> Result<Vec<BackendRequest>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {REQUEST_COLS} FROM backend_requests WHERE session_id=?1
                 ORDER BY id DESC LIMIT ?2"
            ))?
            .query_map(params![session, limit], row_to_request)?
            .collect::<db::Result<_>>()?)
    }

    /// L3：交付位置之后的下一批。没有唤醒记录时返回 `None`。依次选入记录；第一条有资格
    /// 的来信成为自动回复目标，遇到第二条有资格的来信就停在它之前。
    pub fn next_turn_batch(&self, instance: &str, delivered: i64) -> Result<Option<TurnBatch>> {
        if !self.has_wake_after(instance, delivered)? {
            return Ok(None);
        }
        let rows: Vec<TimelineRow> = {
            let conn = self.conn();
            conn.prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            )?
            .query_map(params![instance, delivered, BATCH_SCAN], |r| {
                let payload: String = r.get(4)?;
                Ok(TimelineRow {
                    seq: r.get(0)?,
                    instance_id: r.get(1)?,
                    kind: r.get(2)?,
                    at: r.get(3)?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            })?
            .collect::<db::Result<_>>()?
        };
        let mut out = TurnBatch {
            rows: Vec::new(),
            from: delivered,
            upto: delivered,
            target: None,
        };
        for r in rows {
            if let Some(t) = eligible(&r) {
                if out.target.is_some() {
                    break;
                }
                out.target = Some(t);
            }
            out.upto = r.seq;
            if deliverable(&r.kind) {
                out.rows.push(r);
            }
        }
        if out.rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// 写入 L3 请求（阶段 `pending`）并推进交付位置。实例代次、决策代号、主会话或交付
    /// 位置已变化时不写，返回 `None`。
    pub fn queue_turn(&self, q: &QueueTurn<'_>) -> Result<Option<BackendRequest>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ok = tx
            .query_row(
                "SELECT 1 FROM instances WHERE id=?1 AND epoch=?2 AND decision=?3
                   AND main_session=?4 AND delivered_seq=?5",
                params![q.instance, q.epoch, q.decision, q.session, q.batch.from],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !ok {
            return Ok(None);
        }
        let target = q.batch.target.as_ref().map(|(s, r)| (*s, r.as_str()));
        let id = insert_request(
            &tx,
            q.session,
            q.instance,
            q.epoch,
            q.decision,
            "turn",
            &q.batch.seqs(),
            Some(q.batch.upto),
            Some(q.input),
            target,
            "pending",
        )?;
        tx.execute(
            "UPDATE instances SET delivered_seq=?2 WHERE id=?1",
            params![q.instance, q.batch.upto],
        )?;
        tx.execute(
            "UPDATE backend_sessions SET status='running', updated_at=?2
             WHERE id=?1 AND status IN ('idle','running')",
            params![q.session, now()],
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(Some(req))
    }

    /// L2：写入一条请求（阶段 `pending`）。
    pub fn queue_sub_request(
        &self,
        session: i64,
        epoch: i64,
        input: &str,
    ) -> Result<BackendRequest> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let s = load_session(&tx, session)?;
        let decision: i64 = tx.query_row(
            "SELECT decision FROM instances WHERE id=?1",
            [&s.instance_id],
            |r| r.get(0),
        )?;
        let id = insert_request(
            &tx,
            session,
            &s.instance_id,
            epoch,
            decision,
            "turn",
            &[],
            None,
            Some(input),
            None,
            "pending",
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(req)
    }

    /// 派发结果：回执到达（`running` 并记下回合 ID），或回执丢失（`submitted`）。
    /// 只改尚未结算的请求，返回是否修改。
    pub fn mark_backend_request(
        &self,
        id: i64,
        phase: &str,
        turn_id: Option<&str>,
    ) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE backend_requests SET phase=?2, turn_id=COALESCE(?3, turn_id), updated_at=?4
             WHERE id=?1 AND phase IN ('pending','submitted','running')",
            params![id, phase, turn_id, now()],
        )? == 1)
    }

    /// 派发前记下当前账号连接的标记。
    pub fn mark_dispatched(&self, id: i64, conn_tag: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE backend_requests SET conn_tag=?2, updated_at=?3 WHERE id=?1",
            params![id, conn_tag, now()],
        )?;
        Ok(())
    }

    /// 发 `turn/interrupt` 前记下“发过中断”。
    pub fn mark_interrupt_sent(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE backend_requests SET interrupt_sent=1, updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// 追加：写一条 `steer` 请求（阶段 `submitted`）。交付位置之后、这条来信之前还有要交
    /// 给后端的记录，或代次、决策代号、主会话、交付位置已变化时不写，返回 `None`
    /// （来信留在队列）。
    pub fn record_steer(&self, q: &QueueSteer<'_>) -> Result<Option<BackendRequest>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let ok = tx
            .query_row(
                "SELECT 1 FROM instances WHERE id=?1 AND epoch=?2 AND decision=?3
                   AND main_session=?4 AND delivered_seq=?5",
                params![q.instance, q.epoch, q.decision, q.session, q.from],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !ok {
            return Ok(None);
        }
        let between: i64 = tx.query_row(
            "SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND seq>?2 AND seq<?3
               AND type IN ('message.in','system','job')",
            params![q.instance, q.from, q.row.seq],
            |r| r.get(0),
        )?;
        if between > 0 {
            return Ok(None);
        }
        let id = insert_request(
            &tx,
            q.session,
            q.instance,
            q.epoch,
            q.decision,
            "steer",
            &[q.row.seq],
            Some(q.row.seq),
            Some(q.input),
            Some((q.event_seq, q.route)),
            "submitted",
        )?;
        let req = load_request(&tx, id)?;
        tx.commit()?;
        Ok(Some(req))
    }

    /// 追加被接受：回执的回合与原请求一致。这条来信并入原请求的本批消息，交付位置推进
    /// 到它。返回是否并入（原请求已结算或交付位置已变化时为假，追加记为 `failed`）。
    pub fn merge_steer(&self, steer: i64, into: i64, turn_id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let s = load_request(&tx, steer)?;
        let orig = load_request(&tx, into)?;
        let upto = s.upto.unwrap_or(0);
        let ok = !is_terminal(&orig.phase)
            && s.phase == "submitted"
            && tx.execute(
                "UPDATE instances SET delivered_seq=?2 WHERE id=?1 AND delivered_seq<?2",
                params![s.instance_id, upto],
            )? == 1;
        if ok {
            let mut batch = orig.batch.clone();
            batch.extend(&s.batch);
            tx.execute(
                "UPDATE backend_requests SET batch=?2, updated_at=?3 WHERE id=?1",
                params![into, serde_json::to_string(&batch)?, now()],
            )?;
            tx.execute(
                "UPDATE backend_requests SET phase='completed', turn_id=?2, updated_at=?3
                 WHERE id=?1",
                params![steer, turn_id, now()],
            )?;
        } else {
            tx.execute(
                "UPDATE backend_requests SET phase='failed', diagnostic=?2, updated_at=?3
                 WHERE id=?1 AND phase='submitted'",
                params![steer, "原回合已结束或交付位置已变化", now()],
            )?;
        }
        tx.commit()?;
        Ok(ok)
    }

    /// 追加被拒或结果未知：这条请求终止，来信留在队列。
    pub fn fail_steer(&self, steer: i64, diagnostic: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE backend_requests SET phase='failed', diagnostic=?2, updated_at=?3
             WHERE id=?1 AND phase='submitted'",
            params![steer, diagnostic, now()],
        )?;
        Ok(())
    }

    // ---- 事件 ----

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
    /// 用来输出缺失范围）。
    pub fn backend_events(
        &self,
        session: i64,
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
                 WHERE session_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            )?
            .query_map(params![session, after, limit], |r| {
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

    // ---- 结算 ----

    /// 结算一个请求（见实现文档“结算”）。已是终态的请求不再改变，返回 `None`。
    pub fn settle(&self, s: &Settle) -> Result<Option<Settled>> {
        let mut notify: Vec<(String, i64)> = Vec::new();
        let mut peer: Option<(String, String, crate::manage::peers::Written)> = None;
        let settled = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let req = load_request(&tx, s.request_id)?;
            if is_terminal(&req.phase) {
                return Ok(None);
            }
            let phase = if s.disconnected && s.phase != "failed" {
                "unknown"
            } else {
                s.phase.as_str()
            };
            if !is_terminal(phase) {
                return Err(StoreError::Invalid(format!("phase {phase}")));
            }
            let answers: Vec<&String> = s.final_answers.iter().collect();
            let answer = match answers.as_slice() {
                [one] if !one.trim().is_empty() => Some((*one).clone()),
                _ => None,
            };
            let mut diagnostic = s.diagnostic.clone();
            if answer.is_none() && phase == "completed" {
                let note = format!("该回合有 {} 条最终回答", answers.len());
                diagnostic = Some(match diagnostic {
                    Some(d) => format!("{d}；{note}"),
                    None => note,
                });
            }
            if s.disconnected {
                let note = "派发后执行环境断开过，结果无法核实".to_string();
                diagnostic = Some(match diagnostic {
                    Some(d) => format!("{d}；{note}"),
                    None => note,
                });
            }
            tx.execute(
                "UPDATE backend_requests SET phase=?2, turn_id=COALESCE(?3, turn_id),
                   final_answer=?4, diagnostic=?5, updated_at=?6
                 WHERE id=?1",
                params![
                    req.id,
                    phase,
                    s.turn_id.as_deref(),
                    answer.as_deref(),
                    diagnostic.as_deref(),
                    now()
                ],
            )?;
            let session = load_session(&tx, req.session_id)?;
            tx.execute(
                "UPDATE backend_sessions SET status='idle', updated_at=?2
                 WHERE id=?1 AND status='running'",
                params![session.id, now()],
            )?;
            let turn_id = s.turn_id.clone().or(req.turn_id.clone());
            let mut out_id = None;
            let mut reason = None;
            if session.role == "main" {
                let (oid, why) = self.auto_reply(
                    &tx,
                    &req,
                    &session,
                    phase,
                    answer.as_deref(),
                    turn_id.as_deref(),
                    s.peer_limit,
                    &mut notify,
                    &mut peer,
                )?;
                out_id = oid;
                reason = why;
                let ts = now();
                let payload = json!({
                    "request_id": req.id,
                    "session": session.label(),
                    "client_id": req.client_id,
                    "turn_id": turn_id,
                    "phase": phase,
                    "final_answer": answer,
                    "delivered": out_id.is_some(),
                    "out_id": out_id,
                    "reason": reason,
                    "diagnostic": diagnostic,
                    "batch": req.batch,
                });
                let seq = insert_timeline(&tx, &req.instance_id, "backend.turn", &ts, &payload)?;
                notify.push((req.instance_id.clone(), seq));
                if phase == "unknown" {
                    let ids: Vec<String> = self
                        .batch_message_ids(&tx, &req)?
                        .into_iter()
                        .map(|e| format!("m{e}"))
                        .collect();
                    let text = if ids.is_empty() {
                        format!("backend request r{} result unknown", req.id)
                    } else {
                        format!(
                            "backend request r{} result unknown: messages {} were handed to the backend but the outcome could not be confirmed",
                            req.id,
                            ids.join(", ")
                        )
                    };
                    let seq = insert_system(
                        &tx,
                        &req.instance_id,
                        &json!({"kind": "backend", "text": text}),
                        true,
                        true,
                    )?;
                    notify.push((req.instance_id.clone(), seq));
                }
            } else {
                insert_event(
                    &tx,
                    session.id,
                    Some(req.id),
                    phase,
                    turn_id.as_deref(),
                    None,
                    &json!({"final_answer": answer, "diagnostic": diagnostic}),
                )?;
                if !req.notified {
                    let text = match &answer {
                        Some(a) => {
                            format!("backend {} {phase}: {}", session.label(), first_line(a))
                        }
                        None => format!("backend {} {phase}", session.label()),
                    };
                    let seq = insert_system(
                        &tx,
                        &req.instance_id,
                        &json!({"kind": "backend", "text": text, "session": session.label()}),
                        true,
                        true,
                    )?;
                    notify.push((req.instance_id.clone(), seq));
                    tx.execute(
                        "UPDATE backend_requests SET notified=1 WHERE id=?1",
                        [req.id],
                    )?;
                }
            }
            let request = load_request(&tx, req.id)?;
            tx.commit()?;
            Settled {
                request,
                out_id,
                reason,
            }
        };
        self.notify_items(&notify);
        if let Some((from, target, w)) = &peer {
            after_deliver(self, from, target, w);
        }
        Ok(Some(settled))
    }

    /// 本批与已并入的追加里，来信的入站事件序号。
    fn batch_message_ids(&self, tx: &Conn, req: &BackendRequest) -> Result<Vec<i64>> {
        let mut out = Vec::new();
        for seq in &req.batch {
            let p: Option<String> = tx
                .query_row(
                    "SELECT payload FROM timeline WHERE seq=?1 AND instance_id=?2
                       AND type='message.in'",
                    params![seq, req.instance_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(p) = p
                && let Ok(v) = serde_json::from_str::<Value>(&p)
                && let Some(e) = v["event_seq"].as_i64()
            {
                out.push(e);
            }
        }
        Ok(out)
    }

    /// 自动回复（见实现文档“结算”第 4 步）。返回 (出站编号, 不投递的原因)。
    #[allow(clippy::too_many_arguments)]
    fn auto_reply(
        &self,
        tx: &Conn,
        req: &BackendRequest,
        session: &BackendSession,
        phase: &str,
        answer: Option<&str>,
        turn_id: Option<&str>,
        peer_limit: i64,
        notify: &mut Vec<(String, i64)>,
        peer: &mut Option<(String, String, crate::manage::peers::Written)>,
    ) -> Result<(Option<String>, Option<String>)> {
        let no = |why: &str| Ok((None, Some(why.to_string())));
        if phase != "completed" {
            return no(phase);
        }
        let Some(answer) = answer else {
            return no("no_single_final_answer");
        };
        let Some(target) = req.auto_reply_to else {
            return no("no_target");
        };
        let cur: Option<(i64, i64, Option<i64>)> = tx
            .query_row(
                "SELECT epoch, decision, main_session FROM instances WHERE id=?1",
                [&req.instance_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match cur {
            Some((e, _, _)) if e != req.epoch => return no("epoch_changed"),
            Some((_, d, _)) if d != req.decision => return no("decision_changed"),
            Some((_, _, m)) if m != Some(session.id) => return no("not_main_session"),
            None => return no("instance_missing"),
            _ => {}
        }
        // 目标与已并入的追加消息。
        let mut targets = vec![target];
        if let Some(t) = turn_id {
            let merged: Vec<Option<i64>> = tx
                .prepare(
                    "SELECT auto_reply_to FROM backend_requests WHERE session_id=?1
                       AND kind='steer' AND phase='completed' AND turn_id=?2",
                )?
                .query_map(params![session.id, t], |r| r.get(0))?
                .collect::<db::Result<_>>()?;
            targets.extend(merged.into_iter().flatten());
        }
        for t in &targets {
            let explicit = tx
                .query_row(
                    "SELECT 1 FROM outbox WHERE instance_id=?1 AND reply_to=?2
                       AND kind IN ('reply','ask') AND request_id IS NULL LIMIT 1",
                    params![req.instance_id, t],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if explicit {
                return no("explicit_reply");
            }
        }
        let key = format!("auto:r{}", req.id);
        let route = req.route.clone().unwrap_or_default();
        if let Some(target_instance) = route.strip_prefix("agent:") {
            let m = Outgoing {
                from: &req.instance_id,
                target: target_instance,
                kind: "reply",
                reply_to: Some(target),
                body: answer,
                key: &key,
            };
            match deliver_tx(tx, &m, peer_limit, Some(req.id)) {
                Ok(w) => {
                    let id = w.delivered.out_id.clone();
                    if w.delivered.duplicate {
                        return Ok((Some(id), None));
                    }
                    *peer = Some((req.instance_id.clone(), target_instance.to_string(), w));
                    Ok((Some(id), None))
                }
                Err(e) if e.status.is_server_error() => Err(StoreError::Invalid(format!(
                    "自动回复写入失败：{}",
                    e.message
                ))),
                Err(e) => {
                    tracing::info!(instance = %req.instance_id, request = req.id, "自动回复未投递：{}", e.message);
                    Ok((None, Some(format!("peer: {}", e.code))))
                }
            }
        } else {
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT id FROM outbox WHERE instance_id=?1 AND idem_key=?2",
                    params![req.instance_id, key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = prev {
                return Ok((Some(format!("r{id}")), None));
            }
            let ts = now();
            match insert_outbound(
                tx,
                &OutboundRow {
                    instance: &req.instance_id,
                    kind: "reply",
                    event_seq: target,
                    body: answer,
                    key: Some(&key),
                    digest: None,
                    request_id: Some(req.id),
                    at: &ts,
                },
            ) {
                Ok((id, seq)) => {
                    notify.push((req.instance_id.clone(), seq));
                    Ok((Some(format!("r{id}")), None))
                }
                Err(StoreError::NotFound) => no("message_missing"),
                Err(e) => Err(e),
            }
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
            .create_codex_account("a", "A", "chatgpt", None, 61000)
            .unwrap();
        let b = fx
            .store
            .create_codex_account("b", "B", "api_key", Some("openai"), 61000)
            .unwrap();
        assert_eq!((a.uid, b.uid), (61000, 61001));
        assert_eq!(a.status, "logged_out");
        assert!(matches!(
            fx.store.create_codex_account("a", "A", "chatgpt", None, 61000),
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
        assert_eq!(
            fx.store.backend_request(steer.id).unwrap().phase,
            "completed"
        );
        // 追加不算未结算的回合。
        assert_eq!(fx.store.open_backend_requests(s.id).unwrap().len(), 1);

        // 显式回复了追加的那条来信：整个回合不再自动回复。
        fx.store
            .record_outbound(&fx.id, "reply", &format!("m{}", m2.event_seq), "ok")
            .unwrap();
        let st = fx
            .store
            .settle(&done(turn.id, &["answer"]))
            .unwrap()
            .unwrap();
        assert_eq!(st.reason.as_deref(), Some("explicit_reply"));
        assert!(st.out_id.is_none());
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
        let (events, _) = fx.store.backend_events(sub.id, 0, 10).unwrap();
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
        let (events, oldest) = fx.store.backend_events(s.id, 0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, last);
        assert_eq!(oldest, Some(last));
    }
}
