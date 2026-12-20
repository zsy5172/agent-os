//! 宿主记录的读写。管理端和（将来的）Runtime 都经过这里写入会话记录，
//! 写入成功后通过进程内广播通知订阅者。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::db::{self, Conn, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::util::{now, random_id};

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
    pub runsc_id: Option<String>,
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
}

impl Store {
    pub fn new(conn: Conn, data_dir: &Path) -> Self {
        let (hub, _) = broadcast::channel(1024);
        Self {
            conn: Mutex::new(conn),
            hub,
            data_dir: data_dir.to_path_buf(),
            workspaces: std::sync::OnceLock::new(),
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
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 实例工作区在宿主上的目录。
    pub fn workspace_path(&self, workspace_id: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(workspace_id)
    }

    // ---- 实例 ----

    pub fn create_instance(&self, new: NewInstance) -> Result<Instance> {
        self.create_instance_with(new, None)
    }

    /// 同 [`Store::create_instance`]，`after_insert` 在同一事务里执行，用于保存幂等结果（17）。
    pub fn create_instance_with(
        &self,
        new: NewInstance,
        after_insert: Option<AfterInsert<'_>>,
    ) -> Result<Instance> {
        let id = random_id("inst-");
        let workspace_id = random_id("ws-");
        let ts = now();
        let runtime = serde_json::to_string(&new.runtime)?;
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO instances (id, state, workspace_id, prompt, config_rev, name, backend,
                   model_connection, model, auto_memory, runtime_applied, runtime_pending,
                   created_at, updated_at, description, codex_account, codex_prompt, node_id)
                 VALUES (?1, 'stopped', ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?10, ?11,
                   ?12, ?13, ?14)",
                params![
                    id,
                    workspace_id,
                    new.prompt,
                    new.name,
                    new.backend,
                    new.model_connection,
                    new.model,
                    new.auto_memory,
                    runtime,
                    ts,
                    new.description,
                    new.codex_account,
                    new.codex_prompt,
                    new.node_id
                ],
            )?;
            insert_config_rev(&tx, &id, 1)?;
            insert_routes(&tx, &id, &new.routes)?;
            if let Some(f) = &after_insert {
                f(&tx, &id)?;
            }
            tx.commit()?;
        }
        // 远端实例的工作区在所属节点上创建（18）。
        if new.node_id == crate::supervisor::nodes::LOCAL {
            create_private_dir(&self.workspace_path(&workspace_id))?;
        }
        self.get_instance(&id)
    }

    pub fn get_instance(&self, id: &str) -> Result<Instance> {
        let conn = self.conn();
        load_instance(&conn, id)?.ok_or(StoreError::NotFound)
    }

    pub fn list_instances(&self, include_archived: bool) -> Result<Vec<Instance>> {
        // 两次查询：实例一次、路由一次，不按实例逐个查（扫描每 2 秒一次）。
        let conn = self.conn();
        let rows: Vec<InstanceRow> = conn
            .prepare(&format!(
                "SELECT {INSTANCE_COLS} FROM instances WHERE archived = 0 OR ?1
                 ORDER BY created_at, id"
            ))?
            .query_map([include_archived], row_to_instance)?
            .collect::<db::Result<_>>()?;
        let mut routes: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let pairs: Vec<(String, String)> = conn
            .prepare(
                "SELECT r.instance_id, r.route FROM instance_routes r
                 JOIN instances i ON i.id = r.instance_id
                 WHERE i.archived = 0 OR ?1 ORDER BY r.instance_id, r.route",
            )?
            .query_map([include_archived], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<_>>()?;
        for (id, route) in pairs {
            routes.entry(id).or_default().push(route);
        }
        rows.into_iter()
            .map(|row| {
                let r = routes.remove(&row.0.id).unwrap_or_default();
                finish_instance(row, r)
            })
            .collect()
    }

    /// 按读取时的 `config_rev` 修改配置。修订号不一致时返回冲突，不覆盖。
    pub fn update_instance(
        &self,
        id: &str,
        expected_rev: i64,
        patch: InstancePatch,
    ) -> Result<Instance> {
        self.update_instance_with(id, expected_rev, patch, None)
    }

    /// 同 [`Store::update_instance`]，`after_update` 在同一事务里以新修订号执行（17）。
    /// 没有变化时不执行。
    pub fn update_instance_with(
        &self,
        id: &str,
        expected_rev: i64,
        patch: InstancePatch,
        after_update: Option<AfterUpdate<'_>>,
    ) -> Result<Instance> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let cur = load_instance(&tx, id)?.ok_or(StoreError::NotFound)?;
            if cur.archived {
                return Err(StoreError::Conflict("instance archived".into()));
            }
            if cur.config_rev != expected_rev {
                return Err(StoreError::Conflict("config_rev".into()));
            }
            let mut next = cur.clone();
            if let Some(v) = patch.name {
                next.name = v;
            }
            if let Some(v) = patch.description {
                next.description = v;
            }
            if let Some(v) = patch.backend {
                next.backend = v;
            }
            if let Some(v) = patch.model_connection {
                next.model_connection = v;
            }
            if let Some(v) = patch.model {
                next.model = v;
            }
            if let Some(v) = patch.prompt {
                next.prompt = v;
            }
            if let Some(v) = patch.auto_memory {
                next.auto_memory = v;
            }
            if let Some(v) = patch.runtime {
                next.runtime_pending = v;
            }
            if let Some(v) = patch.codex_account {
                next.codex_account = v;
            }
            if let Some(v) = patch.codex_prompt {
                next.codex_prompt = v;
            }
            let routes_changed = match &patch.routes {
                Some(r) => {
                    let mut a = r.clone();
                    a.sort();
                    a != cur.routes
                }
                None => false,
            };
            let changed = routes_changed
                || next.name != cur.name
                || next.description != cur.description
                || next.backend != cur.backend
                || next.model_connection != cur.model_connection
                || next.model != cur.model
                || next.prompt != cur.prompt
                || next.auto_memory != cur.auto_memory
                || next.runtime_pending != cur.runtime_pending
                || next.codex_account != cur.codex_account
                || next.codex_prompt != cur.codex_prompt;
            if !changed {
                return Ok(cur);
            }
            let rev = cur.config_rev + 1;
            tx.execute(
                "UPDATE instances SET name=?2, backend=?3, model_connection=?4, model=?5,
                   prompt=?6, auto_memory=?7, runtime_pending=?8,
                   config_rev=?9, updated_at=?10, description=?11, codex_account=?12,
                   codex_prompt=?13 WHERE id=?1",
                params![
                    id,
                    next.name,
                    next.backend,
                    next.model_connection,
                    next.model,
                    next.prompt,
                    next.auto_memory,
                    serde_json::to_string(&next.runtime_pending)?,
                    rev,
                    now(),
                    next.description,
                    next.codex_account,
                    next.codex_prompt
                ],
            )?;
            insert_config_rev(&tx, id, rev)?;
            if let Some(routes) = patch.routes {
                // 即时消息绑定由消息入口页管理，实例设置里的入口列表不覆盖它们（22）。
                tx.execute(
                    &format!("DELETE FROM instance_routes WHERE instance_id=?1 AND {NOT_IM_ROUTE}"),
                    [id],
                )?;
                insert_routes(&tx, id, &routes)?;
            }
            if let Some(f) = &after_update {
                f(&tx, rev)?;
            }
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.get_instance(id)
    }

    pub fn set_state(&self, id: &str, state: &str, last_error: Option<&str>) -> Result<()> {
        let before: Option<(String, String)> = {
            let conn = self.conn();
            let before = if matches!(state, "error" | "paused") {
                conn.query_row("SELECT state, name FROM instances WHERE id=?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?
            } else {
                None
            };
            conn.execute(
                "UPDATE instances SET state=?2, last_error=COALESCE(?3, last_error), updated_at=?4 WHERE id=?1",
                params![id, state, last_error, now()],
            )?;
            before
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        // 其他实例进入 error 或 paused 时唤醒管理 Agent（17、runtime.md 暂停）。
        if let Some((prev, name)) = before
            && prev != state
        {
            self.state_notice(id, &name, state, last_error.unwrap_or(""));
        }
        Ok(())
    }

    fn state_notice(&self, id: &str, name: &str, state: &str, why: &str) {
        self.manager_notice(
            Some(id),
            &format!("instance {name} {id} {state}: {why}"),
            true,
        );
    }

    /// 模型循环发现本代不能派发时暂停实例（runtime.md 暂停）。只从运行中的循环状态
    /// 进入，不覆盖握手暂停等其他原因。返回是否改变了状态。
    pub fn pause_loop(&self, id: &str, epoch: i64, why: &str) -> Result<bool> {
        let name: Option<String> = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE instances SET state='paused', last_error=?3, updated_at=?4
                 WHERE id=?1 AND epoch=?2 AND enabled=1 AND state IN ('waiting','thinking','executing')",
                params![id, epoch, why, now()],
            )?;
            if n == 0 {
                return Ok(false);
            }
            let name = tx
                .query_row("SELECT name FROM instances WHERE id=?1", [id], |r| r.get(0))
                .optional()?;
            let key = format!("attention:{id}:{}", crate::util::random_token(12));
            crate::admin::push::queue_event(&tx, &key, Some(id), "attention")?;
            tx.commit()?;
            name
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.state_notice(id, name.as_deref().unwrap_or(""), "paused", why);
        Ok(true)
    }

    /// 暂停的原因消失：改回 `waiting` 并清除最近错误，写一条不唤醒的系统事件。
    /// `epoch` 给出时只恢复这一代。返回是否改变了状态。
    pub fn resume_paused(&self, id: &str, epoch: Option<i64>) -> Result<bool> {
        let name: Option<String> = {
            let conn = self.conn();
            let n = conn.execute(
                "UPDATE instances SET state='waiting', last_error=NULL, updated_at=?3
                 WHERE id=?1 AND state='paused' AND enabled=1 AND (?2 < 0 OR epoch=?2)",
                params![id, epoch.unwrap_or(-1), now()],
            )?;
            if n == 0 {
                return Ok(false);
            }
            conn.query_row("SELECT name FROM instances WHERE id=?1", [id], |r| r.get(0))
                .optional()?
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        self.manager_notice(
            Some(id),
            &format!("instance {} {id} resumed", name.unwrap_or_default()),
            false,
        );
        Ok(true)
    }

    pub fn clear_error(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE instances SET last_error=NULL WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET enabled=?2, updated_at=?3 WHERE id=?1",
            params![id, enabled, now()],
        )?;
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }

    /// 分配新一代：递增代次，生成完整 runsc ID，状态置为 `starting`。
    pub fn begin_boot(&self, id: &str) -> Result<(i64, String)> {
        self.begin_boot_after(id, 0)
    }

    /// 同 [`Self::begin_boot`]，新代次还要大于 `floor`：所属节点报告过更高的代次时不复用（18）。
    pub fn begin_boot_after(&self, id: &str, floor: i64) -> Result<(i64, String)> {
        let out = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let epoch: i64 =
                tx.query_row("SELECT epoch FROM instances WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            let epoch = epoch.max(floor) + 1;
            let runsc_id = format!("aos-{id}-e{epoch}");
            tx.execute(
                "UPDATE instances SET epoch=?2, runsc_id=?3, state='starting', updated_at=?4 WHERE id=?1",
                params![id, epoch, runsc_id, now()],
            )?;
            tx.commit()?;
            (epoch, runsc_id)
        };
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(out)
    }

    /// 沿用已分配的目标代次再启动（重建中断后继续，14）。代次已经变了时返回冲突。
    pub fn begin_boot_at(&self, id: &str, epoch: i64) -> Result<(i64, String)> {
        let runsc_id = format!("aos-{id}-e{epoch}");
        let n = self.conn().execute(
            "UPDATE instances SET runsc_id=?3, state='starting', updated_at=?4
             WHERE id=?1 AND epoch=?2",
            params![id, epoch, runsc_id, now()],
        )?;
        if n != 1 {
            return Err(StoreError::Conflict(format!(
                "实例 {id} 的代次已不是 {epoch}"
            )));
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok((epoch, runsc_id))
    }

    /// 新一代就绪：同一事务写入就绪状态与 `system.booted` 事件，见 04 与 14。
    pub fn finish_boot(&self, id: &str, epoch: i64, boot: Value) -> Result<i64> {
        let ts = now();
        let mut recovered = None;
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE instances SET state='waiting', enabled=1, started_at=?2, last_error=NULL,
                   last_activity_at=?2, updated_at=?2 WHERE id=?1",
                params![id, ts],
            )?;
            let mut payload = boot;
            payload["kind"] = json!("booted");
            payload["epoch"] = json!(epoch);
            let body = serde_json::to_string(&payload)?;
            let inserted = tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.booted', ?2, ?3, NULL, ?4, 1) ON CONFLICT DO NOTHING",
                params![id, epoch.to_string(), body, ts],
            )?;
            let seq = if inserted == 1 {
                let reason = payload["reason"].as_str().unwrap_or("");
                if matches!(reason, "init_crash" | "host_reboot") {
                    recovered = Some(reason.to_string());
                }
                insert_timeline(&tx, id, "system", &ts, &payload)?
            } else {
                tx.query_row(
                    "SELECT seq FROM timeline WHERE instance_id=?1 AND type='system'
                       AND json_extract(payload,'$.kind')='booted' AND json_extract(payload,'$.epoch')=?2",
                    params![id, epoch],
                    |r| r.get(0),
                )?
            };
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: id.into(),
            seq,
        });
        self.notify(Notice::State {
            instance: id.into(),
        });
        // 自动恢复随下一批事件交付给管理 Agent（17）。
        if let Some(reason) = recovered
            && let Ok(i) = self.get_instance(id)
        {
            self.manager_notice(
                Some(id),
                &format!("instance {} {id} recovered: {reason}", i.name),
                false,
            );
        }
        Ok(seq)
    }

    /// 递增决策代号，使迟到的生成结果失效。
    pub fn bump_decision(&self, id: &str) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "UPDATE instances SET decision = decision + 1 WHERE id=?1",
            [id],
        )?;
        Ok(
            conn.query_row("SELECT decision FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?,
        )
    }

    /// 重建系统时采用待应用的运行设置。
    pub fn apply_pending_runtime(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET runtime_applied = runtime_pending, updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    pub fn archive_instance(&self, id: &str) -> Result<()> {
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            // 即时消息绑定在归档时解除，不随恢复归档还原（22）。
            let routes: Vec<String> = tx
                .prepare(&format!(
                    "SELECT route FROM instance_routes WHERE instance_id=?1 AND {NOT_IM_ROUTE}
                     ORDER BY route"
                ))?
                .query_map([id], |r| r.get(0))?
                .collect::<db::Result<_>>()?;
            tx.execute(
                "DELETE FROM im_operators WHERE route IN
                   (SELECT route FROM instance_routes WHERE instance_id=?1)",
                [id],
            )?;
            tx.execute(
                "UPDATE im_chats SET state='unbound' WHERE entry || ':' || chat_key IN
                   (SELECT route FROM instance_routes WHERE instance_id=?1)",
                [id],
            )?;
            tx.execute("DELETE FROM instance_routes WHERE instance_id=?1", [id])?;
            tx.execute(
                "UPDATE instances SET archived=1, enabled=0, state='stopped', archived_at=?2,
                   updated_at=?2, can_manage=0, archived_routes=?3 WHERE id=?1",
                params![id, now(), serde_json::to_string(&routes)?],
            )?;
            tx.commit()?;
        }
        self.notify(Notice::State {
            instance: id.into(),
        });
        Ok(())
    }

    pub fn touch_activity(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET last_activity_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// 最近一次启动通知。
    pub fn last_boot(&self, id: &str) -> Result<Option<TimelineRow>> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                "SELECT seq, instance_id, type, at, payload FROM timeline WHERE instance_id=?1
                   AND type='system' AND json_extract(payload,'$.kind')='booted'
                 ORDER BY seq DESC LIMIT 1",
                [id],
                row_to_timeline,
            )
            .optional()?)
    }

    // ---- 执行节点（18）----

    pub fn list_nodes(&self) -> Result<Vec<NodeRow>> {
        let conn = self.conn();
        let rows = conn
            .prepare(&format!(
                "{NODE_COLS} ORDER BY kind = 'remote', created_at, id"
            ))?
            .query_map((), node_row)?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 节点最后一次上报里某个实例的最高代次（第 3 批“节点上报的实例”）。
    pub fn reported_epoch(&self, node: &str, instance: &str) -> Option<i64> {
        let n = self.get_node(node).ok()?;
        let item = n.report["instances"]
            .as_array()?
            .iter()
            .find(|i| i["instance"] == instance)?
            .clone();
        // 节点的绑定代次和现场代次（14：系统目录标识、现存 bundle）取较大值。
        let mut e = item["max_epoch"]
            .as_i64()
            .unwrap_or(0)
            .max(item["on_disk_epoch"].as_i64().unwrap_or(0));
        for r in item["running"].as_array().into_iter().flatten() {
            if let Some(x) = r
                .as_str()
                .and_then(|r| r.rsplit_once("-e"))
                .and_then(|(_, e)| e.parse::<i64>().ok())
            {
                e = e.max(x);
            }
        }
        Some(e)
    }

    pub fn get_node(&self, id: &str) -> Result<NodeRow> {
        let conn = self.conn();
        conn.query_row(&format!("{NODE_COLS} WHERE id=?1"), [id], node_row)
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 实例所属节点。归属创建后不变，调用方可以缓存。
    pub fn instance_node(&self, instance: &str) -> Result<String> {
        let conn = self.conn();
        conn.query_row(
            "SELECT node_id FROM instances WHERE id=?1",
            [instance],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// 每个节点的实例：`(节点 ID, 实例 ID, 名称, 是否归档)`。
    pub fn node_instances(&self) -> Result<Vec<(String, String, String, bool)>> {
        let conn = self.conn();
        let rows = conn
            .prepare("SELECT node_id, id, name, archived FROM instances ORDER BY created_at, id")?
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<db::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---- 消息 ----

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
                )?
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
                    request_id: None,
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

    // ---- 会话记录 ----

    /// 系统事件。`to_model` 为真时同时写入 `events`，模型会在终端里看到；
    /// `wake` 为假时不单独唤醒模型，随下一批事件交付。
    pub fn record_system(
        &self,
        instance: &str,
        payload: Value,
        to_model: bool,
        wake: bool,
    ) -> Result<i64> {
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_system(&tx, instance, &payload, to_model, wake)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// Commit only a reference to an already durable shared content-addressed file.
    pub fn record_media(
        &self,
        instance: &str,
        epoch: i64,
        digest: &str,
        bytes: Option<&[u8]>,
        payload: Value,
    ) -> Result<TimelineRow> {
        let at = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let owner = load_instance(&tx, instance)?.ok_or(StoreError::NotFound)?;
            if owner.epoch != epoch || owner.backend != "native" || owner.archived {
                return Err(StoreError::Conflict("实例已变更".into()));
            }
            let path = self.native_media_path(digest)?;
            if let Some(bytes) = bytes {
                use std::io::Write as _;
                use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
                let parent = path.parent().expect("attachment directory");
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                let temporary = parent.join(random_id(".upload-"));
                let write = (|| -> std::io::Result<()> {
                    let mut file = std::fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&temporary)?;
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    std::fs::rename(&temporary, &path)?;
                    // Cover newly created digest bucket and attachment store directories.
                    std::fs::File::open(parent)?.sync_all()?;
                    std::fs::File::open(parent.parent().expect("attachment store"))?.sync_all()?;
                    std::fs::File::open(&self.data_dir)?.sync_all()?;
                    Ok(())
                })();
                if write.is_err() {
                    let _ = std::fs::remove_file(&temporary);
                    write?;
                }
            } else if !path.is_file() {
                return Err(StoreError::NotFound);
            }
            let seq = insert_timeline(&tx, instance, "attachment", &at, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(TimelineRow {
            seq,
            instance_id: instance.into(),
            kind: "attachment".into(),
            at,
            payload,
        })
    }

    fn native_media_path(&self, digest: &str) -> Result<PathBuf> {
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::Invalid("invalid media digest".into()));
        }
        Ok(crate::im::attach::stored_path(&self.data_dir, digest))
    }

    pub fn native_media(&self, digest: &str) -> Result<Option<Vec<u8>>> {
        use std::io::Read as _;
        let path = self.native_media_path(digest)?;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut data = Vec::new();
        file.take((crate::media::IMAGE_MAX + 1) as u64)
            .read_to_end(&mut data)?;
        if data.len() > crate::media::IMAGE_MAX || crate::util::sha256_hex(&data) != digest {
            return Err(StoreError::Invalid("media integrity".into()));
        }
        Ok(Some(data))
    }

    pub fn native_media_mime(&self, instance: &str, digest: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT json_extract(payload,'$.mime') FROM timeline WHERE instance_id=?1
                AND type='attachment' AND json_extract(payload,'$.digest')=?2 LIMIT 1",
                params![instance, digest],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// IM expiration must never delete content retained by a native timeline reference.
    pub(crate) fn purge_im_media(&self, digest: &str, cutoff: &str) -> Result<()> {
        let conn = self.conn();
        let eligible: i64 = conn.query_row(
            "SELECT COUNT(*) FROM attachments WHERE digest=?1 AND purged_at IS NULL AND created_at < ?2
             AND NOT EXISTS (SELECT 1 FROM im_pending)
             AND NOT EXISTS (SELECT 1 FROM timeline WHERE type='attachment'
                            AND json_extract(payload,'$.digest')=?1)",
            params![digest, cutoff], |r| r.get(0),
        )?;
        if eligible > 0 {
            match std::fs::remove_file(self.native_media_path(digest)?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            conn.execute(
                "UPDATE attachments SET purged_at=?2 WHERE digest=?1",
                params![digest, now()],
            )?;
        }
        Ok(())
    }

    pub fn record_media_attempt(&self, instance: &str, payload: Value) -> Result<i64> {
        self.record_plain(instance, "media.attempt", payload)
    }

    pub fn rejected_media(
        &self,
        instance: &str,
        start: i64,
        connection: &str,
        model: &str,
    ) -> Result<std::collections::HashSet<i64>> {
        let conn = self.conn();
        let rows = conn.prepare(
            "SELECT payload FROM timeline WHERE instance_id=?1 AND seq>?2 AND type='media.attempt'
             AND json_extract(payload,'$.connection')=?3 AND json_extract(payload,'$.model')=?4"
        )?
        .query_map(params![instance, start, connection, model], |r| r.get::<String>(0))?
        .collect::<db::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|r| serde_json::from_str::<Value>(&r).ok())
            .flat_map(|v| v["rejected"].as_array().cloned().unwrap_or_default())
            .filter_map(|v| v.as_i64())
            .collect())
    }

    pub fn record_generation(&self, instance: &str, payload: Value) -> Result<i64> {
        self.record_plain(instance, "generation", payload)
    }

    pub fn record_script(
        &self,
        instance: &str,
        script_id: &str,
        body: &str,
        job_id: Option<&str>,
    ) -> Result<i64> {
        let ts = now();
        let seq =
            {
                let mut conn = self.conn();
                let tx = conn.transaction()?;
                let (epoch, decision): (i64, i64) = tx.query_row(
                    "SELECT epoch, decision FROM instances WHERE id=?1",
                    [instance],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                tx.execute(
                "INSERT INTO scripts (instance_id, id, epoch, decision, body, phase, job_id, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'dispatching', ?6, ?7)",
                params![instance, script_id, epoch, decision, body.as_bytes(), job_id, ts],
            )?;
                let payload = json!({
                    "script_id": script_id,
                    "epoch": epoch,
                    "decision": decision,
                    "phase": "dispatching",
                    "job_id": job_id,
                    "body": body,
                });
                let seq = insert_timeline(&tx, instance, "script", &ts, &payload)?;
                tx.commit()?;
                seq
            };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn record_observation(&self, instance: &str, obs: &Observation) -> Result<i64> {
        self.record_plain(instance, "observation", serde_json::to_value(obs)?)
    }

    fn record_plain(&self, instance: &str, kind: &str, payload: Value) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let seq = insert_timeline(&tx, instance, kind, &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn timeline_page(
        &self,
        instance: &str,
        before: Option<i64>,
        after: Option<i64>,
        limit: i64,
    ) -> Result<Vec<TimelineRow>> {
        let conn = self.conn();
        let mut rows: Vec<TimelineRow> = if let Some(after) = after {
            conn.prepare(
                "SELECT seq, instance_id, type, at, payload FROM timeline
                 WHERE instance_id=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3",
            )?
            .query_map(params![instance, after, limit], row_to_timeline)?
            .collect::<db::Result<_>>()?
        } else {
            let mut v: Vec<TimelineRow> = conn
                .prepare(
                    "SELECT seq, instance_id, type, at, payload FROM timeline
                     WHERE instance_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",
                )?
                .query_map(
                    params![instance, before.unwrap_or(i64::MAX), limit],
                    row_to_timeline,
                )?
                .collect::<db::Result<_>>()?;
            v.reverse();
            v
        };
        for row in rows.iter_mut().filter(|r| r.kind == "message.out") {
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM outbox WHERE timeline_seq=?1",
                    [row.seq],
                    |r| r.get(0),
                )
                .optional()?;
            row.payload["status"] = json!(status);
        }
        Ok(rows)
    }

    pub fn latest_seq(&self, instance: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM timeline WHERE instance_id=?1",
            [instance],
            |r| r.get(0),
        )?)
    }

    /// 尚未交付给模型的来信数，用于提示“实例已停止，启动后送达”。
    pub fn has_message(&self, instance: &str, event_seq: i64) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM events WHERE instance_id=?1 AND seq=?2",
                params![instance, event_seq],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    // ---- 作业 ----

    pub fn start_job(&self, instance: &str, job_id: &str, command: &str) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let epoch: i64 =
                tx.query_row("SELECT epoch FROM instances WHERE id=?1", [instance], |r| {
                    r.get(0)
                })?;
            tx.execute(
                "INSERT INTO jobs (instance_id, job_id, epoch, command, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                params![instance, job_id, epoch, command, ts],
            )?;
            let payload = json!({"job_id": job_id, "event": "started", "command": command});
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    pub fn finish_job(
        &self,
        instance: &str,
        job_id: &str,
        exit_code: Option<i32>,
        signal: Option<&str>,
    ) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE jobs SET state='done', ended_at=?3, exit_code=?4, signal=?5
                 WHERE instance_id=?1 AND job_id=?2 AND state != 'done'",
                params![instance, job_id, ts, exit_code, signal],
            )?;
            if n == 0 {
                return Err(StoreError::Conflict("job not running".into()));
            }
            let payload =
                json!({"job_id": job_id, "event": "done", "exit": exit_code, "signal": signal});
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// 管理员取消作业：记录作业终态，写一条不单独唤醒模型的系统事件（16、A39）。
    pub fn cancel_job_by_admin(&self, instance: &str, job_id: &str) -> Result<i64> {
        let ts = now();
        let seq = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE jobs SET state='done', ended_at=?3, signal='cancelled', cancelled_by_admin=1
                 WHERE instance_id=?1 AND job_id=?2 AND state != 'done'",
                params![instance, job_id, ts],
            )?;
            if n == 0 {
                return Err(StoreError::Conflict("job not running".into()));
            }
            let payload = json!({"job_id": job_id, "event": "cancelled", "by_admin": true});
            tx.execute(
                "INSERT INTO events (instance_id, source, external_id, body, sender, at, wake)
                 VALUES (?1, 'system.job_cancelled', ?2, ?3, NULL, ?4, 0)",
                params![instance, job_id, serde_json::to_string(&payload)?, ts],
            )?;
            let seq = insert_timeline(&tx, instance, "job", &ts, &payload)?;
            tx.commit()?;
            seq
        };
        self.notify(Notice::Item {
            instance: instance.into(),
            seq,
        });
        Ok(seq)
    }

    /// 停机后结算：本代仍标为运行中的作业记为中断，返回作业号（14）。
    pub fn settle_jobs(&self, instance: &str) -> Result<Vec<String>> {
        let conn = self.conn();
        let ids: Vec<String> = conn
            .prepare(
                "SELECT job_id FROM jobs WHERE instance_id=?1 AND state='running' ORDER BY job_id",
            )?
            .query_map([instance], |r| r.get(0))?
            .collect::<db::Result<_>>()?;
        conn.execute(
            "UPDATE jobs SET state='interrupted', ended_at=?2 WHERE instance_id=?1 AND state='running'",
            params![instance, now()],
        )?;
        Ok(ids)
    }

    pub fn list_jobs(&self, instance: &str) -> Result<Vec<Job>> {
        let conn = self.conn();
        let v = conn
            .prepare(
                "SELECT job_id, epoch, command, state, started_at, ended_at, exit_code, signal,
                   restarts, cancelled_by_admin FROM jobs WHERE instance_id=?1
                 ORDER BY started_at DESC, job_id DESC",
            )?
            .query_map([instance], row_to_job)?
            .collect::<db::Result<_>>()?;
        Ok(v)
    }

    pub fn get_job(&self, instance: &str, job_id: &str) -> Result<Job> {
        self.conn()
            .query_row(
                "SELECT job_id, epoch, command, state, started_at, ended_at, exit_code, signal,
                   restarts, cancelled_by_admin FROM jobs WHERE instance_id=?1 AND job_id=?2",
                params![instance, job_id],
                row_to_job,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    pub fn append_job_output(
        &self,
        instance: &str,
        job_id: &str,
        block: i64,
        stream: &str,
        data: &[u8],
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_output (instance_id, job_id, block, stream, data)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![instance, job_id, block, stream, data],
        )?;
        Ok(())
    }

    pub fn add_job_output_gap(
        &self,
        instance: &str,
        job_id: &str,
        from: i64,
        to: i64,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO job_output_gaps (instance_id, job_id, from_block, to_block) VALUES (?1, ?2, ?3, ?4)",
            params![instance, job_id, from, to],
        )?;
        Ok(())
    }

    pub fn job_output(
        &self,
        instance: &str,
        job_id: &str,
        after: i64,
        limit: i64,
    ) -> Result<(Vec<OutputBlock>, Vec<Gap>)> {
        let conn = self.conn();
        let blocks = conn
            .prepare(
                "SELECT block, stream, data FROM job_output WHERE instance_id=?1 AND job_id=?2
                   AND block>?3 ORDER BY block LIMIT ?4",
            )?
            .query_map(params![instance, job_id, after, limit], |r| {
                let data: Vec<u8> = r.get(2)?;
                Ok(OutputBlock {
                    block: r.get(0)?,
                    stream: r.get(1)?,
                    data: String::from_utf8_lossy(&data).into_owned(),
                })
            })?
            .collect::<db::Result<_>>()?;
        let gaps = conn
            .prepare(
                "SELECT from_block, to_block FROM job_output_gaps WHERE instance_id=?1 AND job_id=?2
                 ORDER BY from_block",
            )?
            .query_map(params![instance, job_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<db::Result<_>>()?;
        Ok((blocks, gaps))
    }

    // ---- 操作 ----

    /// 新建生命周期操作。同一操作者同一幂等键：请求摘要相同返回原操作，不同返回
    /// `KeyReused`；同一实例已有在途的生命周期操作时返回 `InFlight`（17）。
    pub fn create_operation(
        &self,
        actor: &str,
        instance: &str,
        kind: &str,
        key: &str,
        params_json: &Value,
    ) -> std::result::Result<(Operation, bool), OpConflict> {
        let digest =
            request_digest(&json!({"instance": instance, "kind": kind, "params": params_json}));
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(OpConflict::db)?;
        if let Some((op, d)) = find_op_by_key(&tx, actor, key).map_err(OpConflict::Store)? {
            if d.as_deref() == Some(digest.as_str()) {
                return Ok((op, false));
            }
            return Err(OpConflict::KeyReused(Box::new(op)));
        }
        if let Some(op) = tx
            .query_row(
                &format!(
                    "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                       AND phase NOT IN ('succeeded','failed') AND {LIFECYCLE_FILTER}
                     ORDER BY started_at DESC LIMIT 1"
                ),
                [instance],
                row_to_op,
            )
            .optional()
            .map_err(OpConflict::db)?
        {
            return Err(OpConflict::InFlight(Box::new(op)));
        }
        let id = insert_operation(
            &tx,
            &NewOp {
                actor,
                instance: Some(instance),
                kind,
                key,
                digest: &digest,
                params: params_json,
                phase: "pending",
                result: None,
            },
        )
        .map_err(OpConflict::Store)?;
        tx.commit().map_err(OpConflict::db)?;
        drop(conn);
        let op = self.get_operation(&id).map_err(OpConflict::Store)?;
        self.notify(Notice::State {
            instance: instance.into(),
        });
        Ok((op, true))
    }

    /// 按操作者与幂等键查找操作，连同请求摘要。
    pub fn operation_by_key(
        &self,
        actor: &str,
        key: &str,
    ) -> Result<Option<(Operation, Option<String>)>> {
        let conn = self.conn();
        find_op_by_key(&conn, actor, key)
    }

    pub fn get_operation(&self, id: &str) -> Result<Operation> {
        self.conn()
            .query_row(
                &format!("SELECT {OP_COLS} FROM operations WHERE id=?1"),
                [id],
                row_to_op,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// 当前在途的生命周期操作。修改配置和记忆的记录不计入。
    pub fn current_operation(&self, instance: &str) -> Result<Option<Operation>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                       AND phase NOT IN ('succeeded','failed') AND {LIFECYCLE_FILTER}
                     ORDER BY started_at DESC LIMIT 1"
                ),
                [instance],
                row_to_op,
            )
            .optional()?)
    }

    pub fn recent_operations(&self, instance: &str, limit: i64) -> Result<Vec<Operation>> {
        let conn = self.conn();
        let v = conn
            .prepare(&format!(
                "SELECT {OP_COLS} FROM operations WHERE instance_id=?1
                     ORDER BY started_at DESC LIMIT ?2"
            ))?
            .query_map(params![instance, limit], row_to_op)?
            .collect::<db::Result<_>>()?;
        Ok(v)
    }

    pub fn set_operation_phase(&self, op: &Operation, phase: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE operations SET phase=?2 WHERE id=?1",
            params![op.id, phase],
        )?;
        self.notify(Notice::State {
            instance: op.instance_id.clone(),
        });
        Ok(())
    }

    pub fn finish_operation(
        &self,
        op: &Operation,
        ok: bool,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE operations SET phase=?2, result=?3, error=?4, finished_at=?5 WHERE id=?1",
            params![
                op.id,
                if ok { "succeeded" } else { "failed" },
                result,
                error,
                now()
            ],
        )?;
        self.notify(Notice::State {
            instance: op.instance_id.clone(),
        });
        Ok(())
    }

    /// 服务启动时，上一次进程留下的在途操作无法继续，标为失败。
    /// 服务重启时把中断的生命周期操作记为失败。重建（`reset`）不在内：启动核对会继续
    /// 完成它（14）。
    pub fn fail_interrupted_operations(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE operations SET phase='failed', error='服务重启，操作中断', finished_at=?1
             WHERE phase NOT IN ('succeeded','failed') AND kind IN
               ('start','stop','restart','archive','recover')",
            [now()],
        )?)
    }

    /// 服务重启时中断的重建操作，按开始时间排序。
    pub fn interrupted_resets(&self) -> Result<Vec<Operation>> {
        Ok(self
            .conn()
            .prepare(&format!(
                "SELECT {OP_COLS} FROM operations
                 WHERE phase NOT IN ('succeeded','failed') AND kind='reset'
                 ORDER BY started_at"
            ))?
            .query_map((), row_to_op)?
            .collect::<db::Result<_>>()?)
    }

    // ---- 记忆快照 ----

    pub fn save_memory_snapshot(&self, instance: &str, digest: &str, content: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO memory_snapshots (instance_id, digest, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![instance, digest, content, now()],
        )?;
        Ok(())
    }

    pub fn latest_memory_snapshot(
        &self,
        instance: &str,
    ) -> Result<Option<(String, String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT digest, content, created_at FROM memory_snapshots WHERE instance_id=?1
                 ORDER BY id DESC LIMIT 1",
                [instance],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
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
    crate::util::sha256_hex(v.to_string().as_bytes())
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

/// 回复来信的一条出站记录（按原消息的入口路由，`console` 提交即送达）。
pub(crate) struct OutboundRow<'a> {
    pub instance: &'a str,
    pub kind: &'a str,
    /// 回复的入站事件序号。
    pub event_seq: i64,
    pub body: &'a str,
    pub key: Option<&'a str>,
    pub digest: Option<&'a str>,
    /// 自动回复对应的本地请求（13）。
    pub request_id: Option<i64>,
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
            o.request_id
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
    if let Some(r) = o.request_id {
        payload["auto"] = json!(true);
        payload["request_id"] = json!(r);
    }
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

const INSTANCE_COLS: &str = "id, name, enabled, archived, state, epoch, decision, runsc_id, workspace_id, config_rev, prompt, backend, model_connection, model, auto_memory, runtime_applied, runtime_pending, last_error, created_at, updated_at, started_at, last_activity_at, archived_at, can_manage, description, codex_account, codex_prompt, main_session, node_id, address";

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
            runsc_id: r.get(7)?,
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
