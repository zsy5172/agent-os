//! 宿主记录的读写。管理端和（将来的）Runtime 都经过这里写入会话记录，
//! 写入成功后通过进程内广播通知订阅者。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::db::{self, Conn, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::util::{now, random_id};

mod hardware;
mod instances;
pub use hardware::{Grant, HardwareRow, NewHardware, UsbipSource};
mod jobs;
mod memory;
mod messages;
mod nodes;
mod operations;
pub use operations::ResetGate;
mod ports;
pub use ports::PortRow;
mod retention;
pub use retention::Purged;
mod timeline;

/// `console` 是每个实例固定的消息入口，不进入可配置路由表。
pub const CONSOLE: &str = "console";
/// 其他实例经宿主转发的来信入口（17）。
pub const AGENT: &str = "agent";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error(transparent)]
    Db(#[from] db::DbError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone)]
pub enum Notice {
    /// 新的会话记录。
    Item { instance: String, seq: i64 },
    /// 已有记录的状态变化，例如出站回执。
    Update {
        instance: String,
        seq: i64,
        status: String,
    },
    /// 实例状态或在途操作变化。
    State { instance: String },
}

impl Notice {
    pub fn instance(&self) -> &str {
        match self {
            Notice::Item { instance, .. }
            | Notice::Update { instance, .. }
            | Notice::State { instance } => instance,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSettings {
    pub base_system: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub pids: u64,
    pub network: Network,
    /// 运行方式（25）。没有这一项的记录按容器处理。
    #[serde(default)]
    pub isolation: Isolation,
}

/// 实例的运行方式（25，isolation.md）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    Kvm,
    #[default]
    Container,
}

impl Isolation {
    /// 按默认选用的顺序排列。
    pub const ALL: [Isolation; 2] = [Isolation::Kvm, Isolation::Container];

    pub fn as_str(&self) -> &'static str {
        match self {
            Isolation::Kvm => "kvm",
            Isolation::Container => "container",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.as_str() == s)
    }

    /// 节点检查项的名称。
    pub fn check_name(&self) -> String {
        format!("isolation:{}", self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Lan,
    Offline,
}

#[derive(Debug, Clone, Serialize)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub archived: bool,
    pub state: String,
    pub epoch: i64,
    pub decision: i64,
    pub runtime_id: Option<String>,
    pub workspace_id: String,
    pub config_rev: i64,
    pub prompt: String,
    pub backend: String,
    pub model_connection: String,
    pub model: String,
    pub auto_memory: bool,
    pub routes: Vec<String>,
    pub runtime_applied: RuntimeSettings,
    pub runtime_pending: RuntimeSettings,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub last_activity_at: Option<String>,
    pub archived_at: Option<String>,
    /// 管理权（17）。最多一个实例为真。
    pub can_manage: bool,
    /// 简介，`agent peers` 显示（17）。
    pub description: String,
    /// Codex 账号（13）。主后端为 `codex` 或使用 L2 时需要。
    pub codex_account: Option<String>,
    /// 管理员为 Codex 写的补充要求（13）。
    pub codex_prompt: String,
    /// 当前 L3 主会话（13）。
    pub main_session: Option<i64>,
    /// 所属执行节点（18），创建后不变。
    pub node_id: String,
    /// 固定地址（20）。联网实例第一次启动前分配，之后保留。
    pub address: Option<String>,
    /// 有硬件授权（24），提示词附加硬件说明。读出时由授权表算出。
    pub has_hardware: bool,
}

impl Instance {
    pub fn is_running(&self) -> bool {
        matches!(self.state.as_str(), "waiting" | "thinking" | "executing")
    }

    /// 运行中或暂停：沙箱和本代仍在，只是暂不派发（runtime.md 暂停）。
    pub fn is_up(&self) -> bool {
        self.is_running() || self.state == "paused"
    }
}

/// `nodes` 表的一行（18）。
#[derive(Debug, Clone, Serialize)]
pub struct NodeRow {
    pub id: String,
    pub name: String,
    /// `local` 或 `remote`。
    pub kind: String,
    /// `active` 或 `revoked`。
    pub status: String,
    pub public_key: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
    pub report: Value,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub revoked_at: Option<String>,
}

const NODE_COLS: &str = "SELECT id, name, kind, status, public_key, arch, version, report,
    last_seen_at, created_at, updated_at, revoked_at FROM nodes";

fn node_row(r: &db::Row) -> db::Result<NodeRow> {
    let report: String = r.get(7)?;
    Ok(NodeRow {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        status: r.get(3)?,
        public_key: r.get(4)?,
        arch: r.get(5)?,
        version: r.get(6)?,
        report: serde_json::from_str(&report).unwrap_or(Value::Null),
        last_seen_at: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        revoked_at: r.get(11)?,
    })
}

#[derive(Debug, Clone)]
pub struct NewInstance {
    pub name: String,
    pub backend: String,
    pub model_connection: String,
    pub model: String,
    pub prompt: String,
    pub auto_memory: bool,
    pub routes: Vec<String>,
    pub runtime: RuntimeSettings,
    pub description: String,
    pub codex_account: Option<String>,
    pub codex_prompt: String,
    /// 所属执行节点（18）。
    pub node_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct InstancePatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub backend: Option<String>,
    pub model_connection: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub auto_memory: Option<bool>,
    pub routes: Option<Vec<String>>,
    pub runtime: Option<RuntimeSettings>,
    /// `Some(None)` 清除账号。
    pub codex_account: Option<Option<String>>,
    pub codex_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineRow {
    pub seq: i64,
    pub instance_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub at: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Inbound {
    pub message_id: String,
    pub event_seq: i64,
    pub timeline_seq: i64,
    pub duplicate: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Observation {
    pub script_id: String,
    pub job_id: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub exit: Option<i32>,
    pub signal: Option<String>,
    /// 输出被截断时的总字节数。
    pub truncated_total: Option<u64>,
    /// 前台脚本被转为后台作业时的原因。
    pub background: Option<String>,
    /// 追加在观察末尾的提示，例如缺失的输出块、轮数提示和压缩提醒（04、15）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub job_id: String,
    pub epoch: i64,
    pub command: String,
    pub state: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub restarts: i64,
    pub cancelled_by_admin: bool,
}

/// 缺失的输出块区间，含两端。
pub type Gap = (i64, i64);

#[derive(Debug, Clone, Serialize)]
pub struct OutputBlock {
    pub block: i64,
    pub stream: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Operation {
    pub id: String,
    pub instance_id: String,
    pub actor: String,
    pub kind: String,
    pub params: Value,
    pub phase: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

impl Operation {
    pub fn in_flight(&self) -> bool {
        !matches!(self.phase.as_str(), "succeeded" | "failed")
    }
}

/// 新建实例的同一事务里执行的写入，参数为新实例 ID（17）。
pub type AfterInsert<'a> = &'a dyn Fn(&Conn, &str) -> Result<()>;
/// 修改配置的同一事务里执行的写入，参数为新修订号（17）。
pub type AfterUpdate<'a> = &'a dyn Fn(&Conn, i64) -> Result<()>;

pub struct Store {
    conn: Mutex<Conn>,
    hub: broadcast::Sender<Notice>,
    data_dir: PathBuf,
    /// 远端实例的工作区经节点访问（18）。没有设置时只有本机工作区。
    workspaces: std::sync::OnceLock<std::sync::Arc<dyn crate::memory::WorkspaceOpener>>,
    /// 各实例已经提醒过“还没有回复”的来信和提醒时最近的脚本（timeline 序号）。
    pub(crate) reminded: Mutex<std::collections::HashMap<String, (i64, i64)>>,
}

impl Store {
    pub fn new(conn: Conn, data_dir: &Path) -> Self {
        let (hub, _) = broadcast::channel(1024);
        Self {
            conn: Mutex::new(conn),
            hub,
            data_dir: data_dir.to_path_buf(),
            workspaces: std::sync::OnceLock::new(),
            reminded: Mutex::default(),
        }
    }

    pub fn set_workspaces(&self, w: std::sync::Arc<dyn crate::memory::WorkspaceOpener>) {
        let _ = self.workspaces.set(w);
    }

    /// 打开实例的工作区：本机实例直接打开目录，远端实例经所属节点（18）。阻塞调用。
    pub fn open_workspace(
        &self,
        inst: &Instance,
    ) -> std::result::Result<Box<dyn crate::memory::WsOps>, crate::memory::MemoryError> {
        match self.workspaces.get() {
            Some(w) => w.open(inst),
            None => Ok(Box::new(crate::memory::Workspace::open(
                &self.workspace_path(&inst.workspace_id),
            )?)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Notice> {
        self.hub.subscribe()
    }

    pub(crate) fn notify(&self, n: Notice) {
        let _ = self.hub.send(n);
    }

    pub fn conn(&self) -> MutexGuard<'_, Conn> {
        crate::db::blocking(|| self.conn.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 实例工作区在宿主上的目录。
    pub fn workspace_path(&self, workspace_id: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(workspace_id)
    }
}

#[derive(Debug)]
pub enum OpConflict {
    InFlight(Box<Operation>),
    /// 同一操作者用同一个幂等键发出了不同的请求。
    KeyReused(Box<Operation>),
    Store(StoreError),
}

/// 操作表的列，顺序与 `row_to_op` 一致。
pub(crate) const OP_COLS: &str =
    "id, instance_id, kind, params, phase, result, error, started_at, finished_at, actor";

/// 生命周期类操作。只有它们互相排斥（同一实例同时只有一个在途）。
pub(crate) const LIFECYCLE_FILTER: &str =
    "kind IN ('start','stop','restart','reset','archive','recover')";

/// 请求摘要：规范化 JSON 的 SHA-256。
pub fn request_digest(v: &Value) -> String {
    // SDK 可能为 serde_json 启用 preserve_order。与历史摘要一致，对象键始终递归排序。
    let mut canonical = v.clone();
    canonical.sort_all_objects();
    crate::util::sha256_hex(canonical.to_string().as_bytes())
}

pub(crate) struct NewOp<'a> {
    pub actor: &'a str,
    pub instance: Option<&'a str>,
    pub kind: &'a str,
    pub key: &'a str,
    pub digest: &'a str,
    pub params: &'a Value,
    pub phase: &'a str,
    pub result: Option<&'a str>,
}

/// 写入一条操作记录，返回操作 ID。阶段为成功或失败时同时写结束时间。
pub(crate) fn insert_operation(tx: &Conn, op: &NewOp<'_>) -> Result<String> {
    let id = random_id("op-");
    let ts = now();
    let done = matches!(op.phase, "succeeded" | "failed");
    tx.execute(
        "INSERT INTO operations (id, instance_id, actor, kind, idempotency_key, digest, params,
           phase, result, started_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            op.instance,
            op.actor,
            op.kind,
            op.key,
            op.digest,
            op.params.to_string(),
            op.phase,
            op.result,
            ts,
            if done { Some(ts.clone()) } else { None }
        ],
    )?;
    Ok(id)
}

pub(crate) fn find_op_by_key(
    conn: &Conn,
    actor: &str,
    key: &str,
) -> Result<Option<(Operation, Option<String>)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {OP_COLS}, digest FROM operations WHERE actor=?1 AND idempotency_key=?2"
            ),
            params![actor, key],
            |r| Ok((row_to_op(r)?, r.get::<Option<String>>(10)?)),
        )
        .optional()?)
}

impl OpConflict {
    fn db(e: db::DbError) -> Self {
        OpConflict::Store(StoreError::Db(e))
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// 会话记录是否唤醒模型：来信、启动通知、提醒和后台作业的完成会唤醒；
/// `memory.changed`、管理员取消作业等随下一批事件交付（02、15、16）。
/// 其他实例的 `progress` 不唤醒（17）；`notice` 系统事件按写入时的 `wake` 决定。
pub fn wakes(kind: &str, payload: &Value) -> bool {
    match kind {
        "message.in" => {
            !(payload.get("source").and_then(Value::as_str) == Some(AGENT)
                && payload.get("kind").and_then(Value::as_str) == Some("progress"))
        }
        "system" => matches!(
            payload.get("kind").and_then(Value::as_str),
            Some("booted" | "schedule")
        ),
        "job" => payload.get("event").and_then(Value::as_str) == Some("done"),
        _ => false,
    }
}

pub(crate) fn insert_timeline(
    tx: &Conn,
    instance: &str,
    kind: &str,
    at: &str,
    payload: &Value,
) -> db::Result<i64> {
    let seq = tx.query_row(
        "INSERT INTO timeline (instance_id, type, at, payload, wake) VALUES (?1, ?2, ?3, ?4, ?5)
         RETURNING seq",
        params![
            instance,
            kind,
            at,
            payload.to_string(),
            wakes(kind, payload)
        ],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE instances SET last_activity_at=?2 WHERE id=?1",
        params![instance, at],
    )?;
    Ok(seq)
}

/// 一条系统事件（见 [`Store::record_system`]），在调用方的事务里写入。
pub(crate) fn insert_system(
    tx: &Conn,
    instance: &str,
    payload: &Value,
    to_model: bool,
    wake: bool,
) -> Result<i64> {
    let ts = now();
    if to_model {
        let kind = payload["kind"].as_str().unwrap_or("event");
        tx.execute(
            "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)",
            params![
                instance,
                format!("system.{kind}"),
                random_id("x"),
                serde_json::to_string(payload)?,
                ts,
                wake
            ],
        )?;
    }
    let seq = insert_timeline(tx, instance, "system", &ts, payload)?;
    tx.execute(
        "UPDATE timeline SET wake=?2 WHERE seq=?1",
        params![seq, to_model && wake],
    )?;
    Ok(seq)
}

/// 自动回复和显式发送共用出站路径。只有 Codex 后端关联本地请求。
#[derive(Clone, Copy)]
pub(crate) enum OutboundOrigin {
    Explicit,
    Native,
    Codex(i64),
}

impl OutboundOrigin {
    pub(crate) fn request_id(self) -> Option<i64> {
        match self {
            Self::Codex(id) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn mark(self, payload: &mut Value) {
        if !matches!(self, Self::Explicit) {
            payload["auto"] = json!(true);
        }
        if let Self::Codex(id) = self {
            payload["request_id"] = json!(id);
        }
    }
}

/// 回复来信的一条出站记录（按原消息的入口路由，`console` 提交即送达）。
pub(crate) struct OutboundRow<'a> {
    pub instance: &'a str,
    pub kind: &'a str,
    /// 回复的入站事件序号。
    pub event_seq: i64,
    pub body: &'a str,
    pub key: Option<&'a str>,
    pub digest: Option<&'a str>,
    pub origin: OutboundOrigin,
    pub at: &'a str,
}

/// 写出站记录和会话记录，返回 (出站编号, 会话序号)。来信不存在时返回 `NotFound`。
pub(crate) fn insert_outbound(tx: &Conn, o: &OutboundRow<'_>) -> Result<(i64, i64)> {
    let route: String = tx
        .query_row(
            "SELECT source FROM events WHERE seq=?1 AND instance_id=?2",
            params![o.event_seq, o.instance],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)?;
    let status = if route == CONSOLE {
        "delivered"
    } else {
        "queued"
    };
    let id: i64 = tx.query_row(
        "INSERT INTO outbox (instance_id, kind, reply_to, route, body, status, at,
           idem_key, digest, request_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
        params![
            o.instance,
            o.kind,
            o.event_seq,
            route,
            o.body,
            status,
            o.at,
            o.key,
            o.digest,
            o.origin.request_id()
        ],
        |r| r.get(0),
    )?;
    if route == CONSOLE && matches!(o.kind, "reply" | "ask" | "progress") {
        let voice = crate::admin::live::push_reply_state(tx, o.instance, o.event_seq)?;
        match (voice, o.kind) {
            (Some(true), _) | (Some(false), "progress") => {}
            (Some(false), "reply") => crate::admin::push::queue_event(
                tx,
                &format!("console:{id}"),
                Some(o.instance),
                "live_reply",
            )?,
            _ => crate::admin::push::queue_console(tx, id, o.instance, o.kind)?,
        }
    }
    let mut payload = json!({
        "out_id": format!("r{id}"),
        "kind": o.kind,
        "reply_to": format!("m{}", o.event_seq),
        "route": route,
        "body": o.body,
    });
    o.origin.mark(&mut payload);
    let seq = insert_timeline(tx, o.instance, "message.out", o.at, &payload)?;
    tx.execute(
        "UPDATE outbox SET timeline_seq=?2 WHERE id=?1",
        params![id, seq],
    )?;
    Ok((id, seq))
}

fn insert_config_rev(tx: &Conn, id: &str, rev: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO instance_configs (instance_id, rev, prompt, backend, model_connection, model,
           auto_memory, created_at, codex_account, codex_prompt)
         SELECT id, ?2, prompt, backend, model_connection, model, auto_memory, ?3, codex_account,
           codex_prompt
         FROM instances WHERE id=?1",
        params![id, rev, now()],
    )?;
    Ok(())
}

/// 不属于即时消息入口的路由（22）：入口名加冒号开头的路由由消息入口页管理。
const NOT_IM_ROUTE: &str =
    "NOT EXISTS (SELECT 1 FROM im_entries e WHERE route LIKE e.name || ':%')";

pub(crate) fn insert_routes(tx: &Conn, id: &str, routes: &[String]) -> Result<()> {
    for r in routes {
        if r == CONSOLE {
            return Err(StoreError::Invalid("console 是保留入口".into()));
        }
        let im: i64 = tx.query_row(
            "SELECT COUNT(*) FROM im_entries WHERE ?1 LIKE name || ':%'",
            [r],
            |row| row.get(0),
        )?;
        if im > 0 {
            return Err(StoreError::Invalid(format!(
                "{r} 属于即时消息入口，请在消息入口页绑定"
            )));
        }
        let res = tx.execute(
            "INSERT INTO instance_routes (route, instance_id) VALUES (?1, ?2)",
            params![r, id],
        );
        match res {
            Ok(_) => {}
            Err(e) if e.is_unique_violation() => {
                return Err(StoreError::Conflict(format!("route {r}")));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

const INSTANCE_COLS: &str = "id, name, enabled, archived, state, epoch, decision, runtime_id, workspace_id, config_rev, prompt, backend, model_connection, model, auto_memory, runtime_applied, runtime_pending, last_error, created_at, updated_at, started_at, last_activity_at, archived_at, can_manage, description, codex_account, codex_prompt, main_session, node_id, address, EXISTS (SELECT 1 FROM hardware_grants g WHERE g.instance_id = instances.id)";

type InstanceRow = (Instance, String, String);

fn row_to_instance(r: &db::Row) -> db::Result<InstanceRow> {
    Ok((
        Instance {
            id: r.get(0)?,
            name: r.get(1)?,
            enabled: r.get(2)?,
            archived: r.get(3)?,
            state: r.get(4)?,
            epoch: r.get(5)?,
            decision: r.get(6)?,
            runtime_id: r.get(7)?,
            workspace_id: r.get(8)?,
            config_rev: r.get(9)?,
            prompt: r.get(10)?,
            backend: r.get(11)?,
            model_connection: r.get(12)?,
            model: r.get(13)?,
            auto_memory: r.get(14)?,
            routes: Vec::new(),
            runtime_applied: placeholder_runtime(),
            runtime_pending: placeholder_runtime(),
            last_error: r.get(17)?,
            created_at: r.get(18)?,
            updated_at: r.get(19)?,
            started_at: r.get(20)?,
            last_activity_at: r.get(21)?,
            archived_at: r.get(22)?,
            can_manage: r.get(23)?,
            description: r.get(24)?,
            codex_account: r.get(25)?,
            codex_prompt: r.get(26)?,
            main_session: r.get(27)?,
            node_id: r.get(28)?,
            address: r.get(29)?,
            has_hardware: r.get(30)?,
        },
        r.get::<String>(15)?,
        r.get::<String>(16)?,
    ))
}

fn finish_instance(
    (mut inst, applied, pending): InstanceRow,
    routes: Vec<String>,
) -> Result<Instance> {
    inst.runtime_applied = serde_json::from_str(&applied)?;
    inst.runtime_pending = serde_json::from_str(&pending)?;
    inst.routes = routes;
    Ok(inst)
}

fn load_instance(conn: &Conn, id: &str) -> Result<Option<Instance>> {
    let Some(row) = conn
        .query_row(
            &format!("SELECT {INSTANCE_COLS} FROM instances WHERE id=?1"),
            [id],
            row_to_instance,
        )
        .optional()?
    else {
        return Ok(None);
    };
    let routes = conn
        .prepare("SELECT route FROM instance_routes WHERE instance_id=?1 ORDER BY route")?
        .query_map([id], |r| r.get(0))?
        .collect::<db::Result<_>>()?;
    Ok(Some(finish_instance(row, routes)?))
}

fn placeholder_runtime() -> RuntimeSettings {
    RuntimeSettings {
        base_system: String::new(),
        cpu: 0.0,
        memory_mb: 0,
        pids: 0,
        network: Network::Offline,
        isolation: Default::default(),
    }
}

fn row_to_timeline(r: &db::Row) -> db::Result<TimelineRow> {
    let payload: String = r.get(4)?;
    Ok(TimelineRow {
        seq: r.get(0)?,
        instance_id: r.get(1)?,
        kind: r.get(2)?,
        at: r.get(3)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
    })
}

fn row_to_job(r: &db::Row) -> db::Result<Job> {
    Ok(Job {
        job_id: r.get(0)?,
        epoch: r.get(1)?,
        command: r.get(2)?,
        state: r.get(3)?,
        started_at: r.get(4)?,
        ended_at: r.get(5)?,
        exit_code: r.get(6)?,
        signal: r.get(7)?,
        restarts: r.get(8)?,
        cancelled_by_admin: r.get(9)?,
    })
}

fn row_to_op(r: &db::Row) -> db::Result<Operation> {
    let params: String = r.get(3)?;
    Ok(Operation {
        id: r.get(0)?,
        instance_id: r.get::<Option<String>>(1)?.unwrap_or_default(),
        actor: r.get(9)?,
        kind: r.get(2)?,
        params: serde_json::from_str(&params).unwrap_or(Value::Null),
        phase: r.get(4)?,
        result: r.get(5)?,
        error: r.get(6)?,
        started_at: r.get(7)?,
        finished_at: r.get(8)?,
    })
}

#[test]
fn request_digest_sorts_nested_object_keys() {
    let a = json!({"z":[{"b":2,"a":1}],"a":{"d":4,"c":3}});
    let b = json!({"a":{"c":3,"d":4},"z":[{"a":1,"b":2}]});
    let old = crate::util::sha256_hex(br#"{"a":{"c":3,"d":4},"z":[{"a":1,"b":2}]}"#);
    assert_eq!(request_digest(&a), old);
    assert_eq!(request_digest(&b), old);
}
