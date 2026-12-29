//! 生命周期操作的持久化部分（14、16）：启动原因、代次、启动通知、停止与重建。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use tokio::sync::mpsc;

use crate::store::{Instance, Notice, OpConflict, Operation, Store, StoreError};
use crate::supervisor::{DriverError, StartRequest, SupEvent, Supervisor};

/// 启动核对时同时核对的实例数（自定）。
const RECONCILE_PARALLEL: usize = 8;

fn recovery_slots(ordinary_empty: bool, reset_empty: bool) -> (usize, usize) {
    // buffer_unordered requires a nonzero size even for an empty stream.
    if reset_empty {
        (RECONCILE_PARALLEL, 1)
    } else if ordinary_empty {
        (1, RECONCILE_PARALLEL)
    } else {
        (RECONCILE_PARALLEL / 2, RECONCILE_PARALLEL / 2)
    }
}

/// 30 分钟内 沙箱意外退出超过这么多次后不再自动恢复。
const CRASH_LIMIT: usize = 5;
const CRASH_WINDOW_SECS: i64 = 30 * 60;

/// 停止超时后，隔多久看一次沙箱是否已自己退出（自定）。
const EXIT_POLL: Duration = Duration::from_secs(2);

/// 没有人等结果的启动最多试几次（自定）。
const BOOT_TRIES: u32 = 3;
/// 两次之间隔多久（自定）。
const BOOT_RETRY_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};

/// 怎样启动新的一代。
#[derive(Clone, Copy)]
struct Boot {
    /// 写进 `system.booted` 的原因（14）。
    reason: &'static str,
    /// 重建系统目录。
    reset: bool,
    /// 没有人在等结果（服务或宿主重启、沙箱意外退出、实例自己重置）：失败时自动再试。
    /// 管理员自己点的启动马上报错，由他决定。
    auto: bool,
}

pub const KINDS: &[&str] = &["start", "stop", "restart", "reset", "archive"];

pub struct Lifecycle {
    pub store: Arc<Store>,
    pub sup: Arc<dyn Supervisor>,
    stop_timeout: Duration,
    turns: Mutex<HashMap<String, Turn>>,
    /// Main 启动时节点尚未连回。只继续重启前就已存在的重建，不能抢走刚提交的操作。
    deferred_resets: Mutex<HashMap<String, Operation>>,
    /// 实例启动完成后调用：马上接通它的硬件，不等下一次核对。
    booted: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// 一个实例的操作和核对轮流进行：两边都会启动和停止沙箱，同时做会启动两次。后到的等前一个
/// 结束，再按最新的记录判断还要做什么。操作之间另由数据库保证同时只有一个。
type Turn = Arc<tokio::sync::Mutex<()>>;

/// 服务启动时还要核对的本机实例和要继续的重建，见 [`Lifecycle::begin_reconcile`]。
pub struct Reconcile {
    instances: Vec<String>,
    resets: Vec<Operation>,
}

#[derive(Debug, thiserror::Error)]
enum OpError {
    #[error("stop_timed_out")]
    StopTimedOut,
    #[error("{0}")]
    Failed(String),
    /// 第 `epoch` 代没有启动成功，之后会自动再试。实例状态留在 `starting`。
    #[error("{why}。稍后自动再试")]
    BootRetry { epoch: i64, why: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Lifecycle {
    pub fn new(store: Arc<Store>, sup: Arc<dyn Supervisor>, stop_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            store,
            sup,
            stop_timeout,
            turns: Mutex::default(),
            deferred_resets: Mutex::default(),
            booted: OnceLock::new(),
        })
    }

    pub fn on_booted(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.booted.set(Box::new(f));
    }

    fn turn(&self, instance: &str) -> Turn {
        let mut g = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        g.entry(instance.to_string()).or_default().clone()
    }

    /// 提交操作并在后台执行。返回操作和是否新建。
    /// `actor` 是幂等范围：网页管理员为 `admin`，实例为 `agent:<ID>`，宿主自己为
    /// `system:<ID>`（17）。
    pub fn submit(
        self: &Arc<Self>,
        instance: &str,
        kind: &str,
        actor: &str,
        key: &str,
        params: Value,
    ) -> Result<(Operation, bool), OpConflict> {
        let (op, created) = self
            .store
            .create_operation(actor, instance, kind, key, &params)?;
        if created {
            self.spawn_created(op.clone());
        }
        Ok((op, created))
    }

    /// 仅由新建操作并提交成功的调用方启动，重放不再执行。
    pub(crate) fn spawn_created(self: &Arc<Self>, op: Operation) {
        let this = self.clone();
        tokio::spawn(async move {
            if this.run(&op).await {
                this.resume_after_exit(op).await;
            }
        });
    }

    /// 停止超时后沙箱往往稍晚一点自己退出。等它退出后把原来的操作接着做完，否则实例一直
    /// 停在 `stopping` 或 `resetting`。期间有了新的操作就由新的操作处理。
    async fn resume_after_exit(self: Arc<Self>, op: Operation) {
        let id = &op.instance_id;
        loop {
            tokio::time::sleep(EXIT_POLL).await;
            // 节点查询可能很慢。等它返回后再和管理员的操作串行核对，以免重新执行已被
            // 新操作取代的归档或重建。锁内不等网络，新提交的操作由在途检查互斥。
            let exited = self.sup.has_exited(id).await;
            let turn = self.turn(id);
            let _turn = turn.lock().await;
            match self.store.get_instance(id) {
                Ok(i) if !matches!(i.state.as_str(), "stopping" | "resetting") => return,
                Err(StoreError::NotFound) => return,
                Err(_) => continue,
                _ => {}
            }
            match self.store.is_last_operation(&op) {
                Ok(false) => return,
                Ok(true) if exited => {}
                _ => continue,
            }
            tracing::info!(instance = %id, op = %op.id, "沙箱在停止超时后已退出，继续 {}", op.kind);
            let (actor, key) = (format!("system:{id}"), format!("resume-{}", op.id));
            if let Err(e) = self.submit(id, &op.kind, &actor, &key, op.params.clone()) {
                tracing::warn!(instance = %id, op = %op.id, "没有继续停止超时的操作：{e:?}");
                if matches!(e, OpConflict::Store(_)) {
                    continue;
                }
            }
            return;
        }
    }

    /// 执行并记录结果。因停止超时而失败时返回真。
    async fn run(self: &Arc<Self>, op: &Operation) -> bool {
        let turn = self.turn(&op.instance_id);
        let _turn = turn.lock().await;
        let res = self.execute(op).await;
        let timed_out = matches!(res, Err(OpError::StopTimedOut));
        let _ = match res {
            Ok(result) => self.store.finish_operation(op, true, Some(&result), None),
            Err(e) => {
                tracing::warn!(op = %op.id, instance = %op.instance_id, "操作失败：{e}");
                self.store
                    .finish_operation(op, false, None, Some(&e.to_string()))
            }
        };
        timed_out
    }

    async fn execute(self: &Arc<Self>, op: &Operation) -> Result<String, OpError> {
        let inst = self.store.get_instance(&op.instance_id)?;
        if inst.archived {
            return Err(OpError::Failed("实例已归档".into()));
        }
        let flag = |k: &str| op.params.get(k).and_then(Value::as_bool).unwrap_or(false);
        match op.kind.as_str() {
            "start" => {
                if self.alive_and_running(&inst) {
                    return Ok("already_running".into());
                }
                // 暂停或故障时沙箱可能仍在：按重启处理，先停止旧沙箱再启动新一代。
                let inst = if self.sup.is_alive(&inst.id) {
                    self.store.set_operation_phase(op, "stopping")?;
                    self.stop(&inst, false).await?;
                    self.store.get_instance(&inst.id)?
                } else {
                    inst
                };
                self.store.set_operation_phase(op, "starting")?;
                let first = inst.epoch == 0;
                let how = Boot {
                    reason: if first {
                        "first_start"
                    } else {
                        "admin_restart"
                    },
                    reset: first,
                    auto: false,
                };
                self.boot(&inst, how).await?;
                Ok("started".into())
            }
            "stop" => {
                self.store.set_operation_phase(op, "stopping")?;
                self.stop(&inst, flag("force")).await?;
                Ok("stopped".into())
            }
            "restart" => {
                self.store.set_operation_phase(op, "stopping")?;
                self.stop(&inst, flag("force")).await?;
                self.store.set_operation_phase(op, "starting")?;
                let inst = self.store.get_instance(&inst.id)?;
                let how = Boot {
                    reason: "admin_restart",
                    reset: false,
                    auto: false,
                };
                self.boot(&inst, how).await?;
                Ok("restarted".into())
            }
            "reset" => {
                self.store.set_operation_phase(op, "stopping")?;
                self.stop_inner(&inst, flag("force"), "resetting").await?;
                self.store.bump_decision(&inst.id)?;
                self.store.apply_pending_runtime(&inst.id)?;
                self.store.set_operation_phase(op, "starting")?;
                let inst = self.store.get_instance(&inst.id)?;
                // 实例内 `agent reset` 记为 agent_reset，管理端重置记为 admin_reset（14）。
                let auto = op.params.get("reason").and_then(Value::as_str) == Some("agent_reset");
                let how = Boot {
                    reason: if auto { "agent_reset" } else { "admin_reset" },
                    reset: true,
                    auto,
                };
                self.boot(&inst, how).await?;
                Ok("reset".into())
            }
            "recover" => {
                // 沙箱意外退出（14）：只在实例仍启用、代次未变且驱动报告不存活时恢复。
                let epoch = op.params.get("epoch").and_then(Value::as_i64);
                if !inst.enabled || Some(inst.epoch) != epoch || self.sup.is_alive(&inst.id) {
                    return Ok("skipped".into());
                }
                self.store.set_operation_phase(op, "stopping")?;
                let _ = self.sup.stop(&inst.id, true, self.stop_timeout).await;
                self.store.bump_decision(&inst.id)?;
                self.store.settle_jobs(&inst.id)?;
                // Main 持续运行时，远端 Linux 重启也会由旧 bridge 的退出触发恢复。
                let rebooted = self.host_rebooted(&inst)? == Some(true);
                if !rebooted {
                    let n = self.store.record_crash(&inst.id, CRASH_WINDOW_SECS)?;
                    if n > CRASH_LIMIT {
                        let msg = format!("沙箱在 30 分钟内意外退出 {n} 次，已停止自动恢复");
                        self.store.set_state(&inst.id, "error", Some(&msg))?;
                        return Err(OpError::Failed(msg));
                    }
                }
                self.store.set_operation_phase(op, "starting")?;
                let inst = self.store.get_instance(&inst.id)?;
                let how = Boot {
                    reason: if rebooted {
                        "host_reboot"
                    } else {
                        "init_crash"
                    },
                    reset: false,
                    auto: true,
                };
                self.boot(&inst, how).await?;
                Ok("recovered".into())
            }
            "archive" => {
                self.store.set_operation_phase(op, "stopping")?;
                self.stop(&inst, flag("force")).await?;
                self.store.archive_instance(&inst.id)?;
                Ok("archived".into())
            }
            other => Err(OpError::Failed(format!("未知操作 {other}"))),
        }
    }

    fn alive_and_running(&self, inst: &Instance) -> bool {
        inst.is_running() && self.sup.is_alive(&inst.id)
    }

    async fn stop(&self, inst: &Instance, force: bool) -> Result<(), OpError> {
        self.stop_inner(inst, force, "stopping").await?;
        self.store.set_state(&inst.id, "stopped", None)?;
        Ok(())
    }

    /// 保存停机意图、停止派发、停止沙箱并结算作业。
    async fn stop_inner(&self, inst: &Instance, force: bool, state: &str) -> Result<(), OpError> {
        self.store.set_enabled(&inst.id, false)?;
        self.store.bump_decision(&inst.id)?;
        if !self.sup.is_alive(&inst.id) && !matches!(inst.state.as_str(), "stopping" | "resetting")
        {
            if state == "resetting" {
                self.store.set_state(&inst.id, state, None)?;
            }
            self.end_newer(inst).await?;
            self.store.settle_jobs(&inst.id)?;
            return Ok(());
        }
        self.store.set_state(&inst.id, state, None)?;
        match self.sup.stop(&inst.id, force, self.stop_timeout).await {
            Ok(()) => {
                self.end_newer(inst).await?;
                self.store.settle_jobs(&inst.id)?;
                Ok(())
            }
            Err(DriverError::Timeout) => Err(OpError::StopTimedOut),
            Err(e) => {
                self.store
                    .set_state(&inst.id, "error", Some(&e.to_string()))?;
                Err(OpError::Failed(e.to_string()))
            }
        }
    }

    /// 现场留下的这个实例的沙箱，按代次排序（18）：本机看实例目录里的 bundle，远端看节点
    /// 最后一次上报。其中有的可能已经停止，清理时按 ID 再核对。
    fn on_site(&self, inst: &Instance) -> Vec<(i64, String)> {
        if inst.node_id == crate::supervisor::nodes::LOCAL {
            crate::supervisor::rootfs::bundles(
                &self.store.data_dir().join("instances").join(&inst.id),
            )
        } else {
            self.store.reported_sandboxes(&inst.node_id, &inst.id)
        }
    }

    /// 停止并清理现场的一个沙箱。停不掉时实例进入 `error`，操作失败。
    async fn reap_site(&self, inst: &Instance, runtime_id: &str) -> Result<(), OpError> {
        if let Err(e) = self.sup.reap(&inst.id, runtime_id).await {
            let msg = format!("现场的沙箱 {runtime_id} 无法停止：{e}");
            self.store.set_state(&inst.id, "error", Some(&msg))?;
            return Err(OpError::Failed(msg));
        }
        Ok(())
    }

    /// 管理员停止或重建时，停掉比记录新的沙箱（数据库从备份恢复后，18）。先把记录改为
    /// 其中最新的一代：中途退出或节点离线时，之后的核对按停用的实例继续清理；它用过的
    /// 代次也不会再分配。
    async fn end_newer(&self, inst: &Instance) -> Result<(), OpError> {
        let mut newer = self.on_site(inst);
        newer.retain(|(e, _)| *e > inst.epoch);
        if let Some((epoch, runtime_id)) = newer.last() {
            self.store.record_newer(&inst.id, *epoch, runtime_id)?;
        }
        for (_, runtime_id) in &newer {
            self.reap_site(inst, runtime_id).await?;
        }
        Ok(())
    }

    /// 启动新一代：递增代次，驱动就绪后写入 `system.booted`。
    async fn boot(self: &Arc<Self>, inst: &Instance, how: Boot) -> Result<(), OpError> {
        self.boot_with(inst, how, None).await
    }

    /// 同 [`Self::boot`]；`reuse` 为已分配的目标代次时沿用它，不再递增（重建中断后继续）。
    async fn boot_with(
        self: &Arc<Self>,
        inst: &Instance,
        how: Boot,
        reuse: Option<i64>,
    ) -> Result<(), OpError> {
        let r = self.boot_once(inst, how, reuse, 1).await;
        if let Err(OpError::BootRetry { epoch, .. }) = &r {
            let (this, id, epoch) = (self.clone(), inst.id.clone(), *epoch);
            tokio::spawn(async move { this.retry_boot(id, epoch, how).await });
        }
        r
    }

    /// 自动再试没有启动成功的实例。两次之间放开这个实例，管理员可以停止或自己启动；代次、
    /// 状态变了，或者有操作在等，就不再管它。
    async fn retry_boot(self: Arc<Self>, id: String, mut epoch: i64, how: Boot) {
        for n in 2..=BOOT_TRIES {
            tokio::time::sleep(BOOT_RETRY_DELAY).await;
            let turn = self.turn(&id);
            let _turn = turn.lock().await;
            let Ok(inst) = self.store.get_instance(&id) else {
                return;
            };
            if inst.archived
                || !inst.enabled
                || inst.epoch != epoch
                || inst.state != "starting"
                || self.sup.is_alive(&id)
                || !matches!(self.store.current_operation(&id), Ok(None))
            {
                return;
            }
            tracing::info!(instance = %id, "第 {n} 次启动");
            match self.boot_once(&inst, how, None, n).await {
                Err(OpError::BootRetry { epoch: e, why }) => {
                    tracing::warn!(instance = %id, "启动失败，稍后再试：{why}");
                    epoch = e;
                }
                Err(e) => return tracing::warn!(instance = %id, "启动失败：{e}"),
                Ok(()) => return,
            }
        }
    }

    /// 本机实例目录里留下的最高代次（系统目录标识与现存 bundle，14、18）。远端实例由
    /// 节点上报。
    fn local_epoch(&self, inst: &Instance) -> i64 {
        if inst.node_id != crate::supervisor::nodes::LOCAL {
            return 0;
        }
        crate::supervisor::rootfs::on_disk_epoch(
            &self.store.data_dir().join("instances").join(&inst.id),
        )
    }

    /// 启动一次，`n` 是第几次。
    async fn boot_once(
        &self,
        inst: &Instance,
        how: Boot,
        reuse: Option<i64>,
        n: u32,
    ) -> Result<(), OpError> {
        self.store.set_enabled(&inst.id, true)?;
        // 重试期间留着上一次失败的原因，管理页显示它。
        if n == 1 {
            self.store.clear_error(&inst.id)?;
        }
        // 新代次取数据库记录、节点上报和本机现场的较大值再加一，不重复使用代次（18）。
        let floor = self
            .store
            .reported_epoch(&inst.node_id, &inst.id)
            .unwrap_or(0)
            .max(self.local_epoch(inst));
        // 联网实例第一次启动前分配固定地址，之后保留（20）。
        let address = match inst.runtime_applied.network {
            crate::store::Network::Lan if self.sup.name() != "sim" => {
                let subnet = self.store.node_subnet(&inst.node_id)?.ok_or_else(|| {
                    OpError::Failed(format!(
                        "节点 {} 还没有确认实例网段，联网实例不能启动",
                        inst.node_id
                    ))
                })?;
                match self.store.ensure_address(inst, &subnet) {
                    Ok(a) => Some(a),
                    Err(e) => {
                        self.store
                            .set_state(&inst.id, "error", Some(&e.to_string()))?;
                        return Err(OpError::Failed(e.to_string()));
                    }
                }
            }
            _ => None,
        };
        // 现场还在的其他代先停止并清理，不让两代同时写同一个工作区（18）。节点离线时在这里
        // 失败，不占用新代次，节点回来后仍能接回原来的沙箱。
        for (e, runtime_id) in self.on_site(inst) {
            if Some(e) != reuse {
                self.reap_site(inst, &runtime_id).await?;
            }
        }
        let (epoch, runtime_id) = match reuse {
            Some(e) => self.store.begin_boot_at(&inst.id, e)?,
            None => self.store.begin_boot_after(&inst.id, floor)?,
        };
        let req = StartRequest {
            address,
            instance: inst.id.clone(),
            epoch,
            runtime_id,
            workspace_id: inst.workspace_id.clone(),
            workspace: self.store.workspace_path(&inst.workspace_id),
            runtime: inst.runtime_applied.clone(),
            reset_system: how.reset,
            // 没有人等结果时多等一会儿：机器刚开机、几台一起启动时常常只差几秒，停掉重来更慢。
            patience: match (how.auto, n) {
                (false, _) => 1,
                (true, 1) => 2,
                (true, _) => 4,
            },
        };
        match self.sup.start(req).await {
            Ok(info) => {
                self.finish_boot(&inst.id, epoch, how.reason, how.reset, info.lan_address)?;
                Ok(())
            }
            // 本机或节点用不了（`Unavailable`）时再试也一样；节点回来后另有核对。
            Err(DriverError::Failed(why)) if how.auto && n < BOOT_TRIES => {
                let note = format!("第 {n} 次启动没有成功：{why}。稍后自动再试");
                self.store.set_state(&inst.id, "starting", Some(&note))?;
                Err(OpError::BootRetry { epoch, why })
            }
            Err(e) => {
                self.store
                    .set_state(&inst.id, "error", Some(&e.to_string()))?;
                Err(OpError::Failed(e.to_string()))
            }
        }
    }

    fn finish_boot(
        &self,
        id: &str,
        epoch: i64,
        reason: &str,
        reset_system: bool,
        lan_address: Option<String>,
    ) -> Result<(), StoreError> {
        let payload = json!({
            "reason": reason,
            "system_kept": !reset_system,
            "interrupted_jobs": self.interrupted_jobs(id)?,
            "lan_address": lan_address,
        });
        self.store.interrupt_old_scripts(id, epoch)?;
        self.store.finish_boot(id, epoch, payload)?;
        if let Some(f) = self.booted.get() {
            f();
        }
        Ok(())
    }

    /// 最近一次就绪的那一代里中断的作业。
    fn interrupted_jobs(&self, id: &str) -> Result<Vec<String>, StoreError> {
        let last = self.store.booted_epoch(id)?;
        Ok(self
            .store
            .list_jobs(id)?
            .into_iter()
            .filter(|j| Some(j.epoch) == last && j.state == "interrupted")
            .map(|j| j.job_id)
            .collect())
    }

    /// 服务启动时核对：中断的操作标为失败；仍启用的实例先尝试接回运行中的沙箱，
    /// 接不回时重新启动。驱动记录宿主 boot id 时，boot id 未变说明宿主没有重启，
    /// 记为 `init_crash`，否则记为 `host_reboot`。停用的实例若仍有沙箱在运行（停机
    /// 途中服务退出），强制停止并清理，结算作业，状态复位为 `stopped`。
    pub async fn reconcile(self: &Arc<Self>) -> anyhow::Result<()> {
        let plan = self.begin_reconcile()?;
        self.finish_reconcile(plan).await
    }

    /// 核对的第一步，只改数据库。要在接受新操作之前完成：之后提交的操作不能算作中断。
    pub fn begin_reconcile(&self) -> anyhow::Result<Reconcile> {
        let n = self.store.fail_interrupted_operations()?;
        if n > 0 {
            tracing::warn!("{n} 个操作因服务重启中断");
        }
        // 中断的重建继续完成（14），这些实例不再走普通核对。
        let resets = self.store.interrupted_resets()?;
        let mut resetting = std::collections::HashSet::new();
        let mut local_resets = Vec::new();
        for op in resets {
            if !resetting.insert(op.instance_id.clone()) {
                self.store
                    .finish_operation(&op, false, None, Some("服务重启，操作中断"))?;
            } else if self.store.instance_node(&op.instance_id)? == crate::supervisor::nodes::LOCAL
            {
                local_resets.push(op);
            } else {
                self.deferred_resets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(op.instance_id.clone(), op);
            }
        }
        // 远端实例等节点连上后核对（`reconcile_node`）。
        let mut list = self.store.list_instances(false)?;
        list.retain(|i| {
            i.node_id == crate::supervisor::nodes::LOCAL
                && !self.sup.is_alive(&i.id)
                && !resetting.contains(&i.id)
        });
        // 宿主重启过，沙箱肯定不在了：先改成启动中，排队等启动时不显示成还在运行。
        for i in &list {
            if i.enabled && self.host_rebooted(i)? == Some(true) {
                self.store.set_state(&i.id, "starting", None)?;
            }
        }
        Ok(Reconcile {
            instances: list.into_iter().map(|i| i.id).collect(),
            resets: local_resets,
        })
    }

    /// 上次启动成功之后，运行这个实例的机器是否重启过。驱动不记录 boot id，或者实例从来没有
    /// 启动成功时为空。
    fn host_rebooted(&self, inst: &Instance) -> Result<Option<bool>, StoreError> {
        if !self.sup.tracks_boot_id() {
            return Ok(None);
        }
        let old = self.store.boot_id(&inst.id)?;
        Ok(match (old, self.sup.boot_id(&inst.id)) {
            (Some(old), Some(now)) => Some(old != now),
            _ => None,
        })
    }

    /// 核对的第二步：接回、启动或清理每个实例。这时管理端已经可以使用，先提交的操作和核对
    /// 轮流进行。
    pub async fn finish_reconcile(self: &Arc<Self>, plan: Reconcile) -> anyhow::Result<()> {
        // 各实例互不拖累：并行核对，最多同时 8 个（自定）。一个实例握手超时不再
        // 推迟其他实例。
        use futures::StreamExt;
        let (list, resets) = (plan.instances, plan.resets);
        // Reserve slots for both kinds of work, so stalled resets cannot occupy
        // every slot and delay recovery of healthy instances. Total concurrency stays at 8.
        let (ordinary_slots, reset_slots) = recovery_slots(list.is_empty(), resets.is_empty());
        let ordinary = futures::stream::iter(list)
            .map(|id| async move {
                let turn = self.turn(&id);
                let _turn = turn.lock().await;
                // 等待期间操作可能已经启动、停止或归档了它。
                let inst = self.store.get_instance(&id)?;
                if inst.archived || self.sup.is_alive(&id) {
                    return Ok(());
                }
                self.reconcile_local(&inst).await
            })
            .buffer_unordered(ordinary_slots)
            .collect::<Vec<anyhow::Result<()>>>();
        let reset = futures::stream::iter(resets)
            .map(|op| async move {
                let turn = self.turn(&op.instance_id);
                let _turn = turn.lock().await;
                self.continue_reset(&op).await
            })
            .buffer_unordered(reset_slots)
            .collect::<Vec<()>>();
        let (results, _) = futures::future::join(ordinary, reset).await;
        results.into_iter().collect()
    }

    /// 继续服务重启时中断的重建（14 的“重建中断后如何判断进度”）：目标在运行就接回；
    /// 否则清理残留沙箱，已分配目标代次就沿用它再启动，由系统目录标识决定是否解包。
    /// 现场比目标代次还新（备份取自重建途中）时不继续，暂停等管理员。
    async fn continue_reset(self: &Arc<Self>, op: &Operation) {
        let newer = self
            .store
            .get_instance(&op.instance_id)
            .and_then(|i| self.pause_newer(&i, "本机现场", self.local_epoch(&i)));
        if let Ok(Some(why)) = newer {
            let _ = self.store.finish_operation(op, false, None, Some(&why));
            return;
        }
        let res = async {
            let inst = self.store.get_instance(&op.instance_id)?;
            if inst.archived {
                return Err(OpError::Failed("实例已归档".into()));
            }
            let reason = match op.params.get("reason").and_then(Value::as_str) {
                Some("agent_reset") => "agent_reset",
                _ => "admin_reset",
            };
            // 就绪事件和实例状态已提交，只有操作结果还没来得及写。绝不能再次清空系统盘。
            if op.phase == "starting"
                && inst.is_up()
                && self.store.booted_epoch(&inst.id)? == Some(inst.epoch)
            {
                self.reconcile_one(&inst)
                    .await
                    .map_err(|e| OpError::Failed(e.to_string()))?;
                return Ok("reset".to_string());
            }
            // 只有重建已进入启动阶段，starting 才可能是本次重建的目标。
            let target = (op.phase == "starting" && inst.state == "starting" && inst.epoch > 0)
                .then_some(inst.epoch);
            if let (Some(_), Some(rid)) = (target, inst.runtime_id.as_deref()) {
                match self.sup.adopt(&inst.id, inst.epoch, rid).await {
                    Ok(true) => {
                        let address = self.sup.stats(&inst.id).and_then(|s| s.lan_address);
                        self.finish_boot(&inst.id, inst.epoch, reason, true, address)?;
                        return Ok("reset".to_string());
                    }
                    Err(e) => return Err(OpError::Failed(e.to_string())),
                    Ok(false) => {}
                }
            }
            if let Some(rid) = inst.runtime_id.as_deref()
                && inst.epoch > 0
            {
                self.sup
                    .reap(&inst.id, rid)
                    .await
                    .map_err(|e| OpError::Failed(format!("残留沙箱无法清理：{e}")))?;
            }
            self.store.settle_jobs(&inst.id)?;
            if target.is_none() {
                self.store.bump_decision(&inst.id)?;
                self.store.apply_pending_runtime(&inst.id)?;
            }
            self.store.set_operation_phase(op, "starting")?;
            let inst = self.store.get_instance(&inst.id)?;
            tracing::info!(instance = %inst.id, "继续服务重启前中断的重建");
            let how = Boot {
                reason,
                reset: true,
                auto: true,
            };
            self.boot_with(&inst, how, target).await?;
            Ok("reset".to_string())
        }
        .await;
        let _ = match res {
            Ok(r) => self.store.finish_operation(op, true, Some(&r), None),
            Err(e) => {
                tracing::warn!(op = %op.id, instance = %op.instance_id, "继续重建失败：{e}");
                if let Ok(inst) = self.store.get_instance(&op.instance_id)
                    && !matches!(inst.state.as_str(), "error" | "paused")
                    && !matches!(e, OpError::BootRetry { .. })
                {
                    let _ = self
                        .store
                        .set_state(&inst.id, "error", Some(&e.to_string()));
                }
                self.store
                    .finish_operation(op, false, None, Some(&e.to_string()))
            }
        };
    }

    /// 现场的代次高于记录（数据库从备份恢复）时暂停实例并返回原因：不接回、不解包、
    /// 不清理、不启动（14、18）。
    fn pause_newer(
        &self,
        inst: &Instance,
        site: &str,
        epoch: i64,
    ) -> Result<Option<String>, StoreError> {
        if epoch <= inst.epoch {
            return Ok(None);
        }
        let why = format!(
            "{site}的代次 {epoch} 高于记录的代次 {}，现场不明，请确认后启动或重建",
            inst.epoch
        );
        tracing::warn!(instance = %inst.id, "{why}");
        if inst.state != "paused" {
            self.store.set_state(&inst.id, "paused", Some(&why))?;
        }
        Ok(Some(why))
    }

    /// 本机实例的启动核对：现场比记录新时暂停，否则照常核对。
    async fn reconcile_local(self: &Arc<Self>, inst: &Instance) -> anyhow::Result<()> {
        if self
            .pause_newer(inst, "本机现场", self.local_epoch(inst))?
            .is_some()
        {
            return Ok(());
        }
        self.reconcile_one(inst).await
    }

    /// 核对一个实例（服务启动和节点会话建立时）。
    async fn reconcile_one(self: &Arc<Self>, inst: &crate::store::Instance) -> anyhow::Result<()> {
        if inst.enabled {
            if let Some(rid) = inst.runtime_id.as_deref()
                && inst.epoch > 0
            {
                match self.sup.adopt(&inst.id, inst.epoch, rid).await {
                    Ok(true) => {
                        if !inst.is_running() {
                            self.store.set_state(&inst.id, "waiting", None)?;
                        }
                        return Ok(());
                    }
                    // 驱动已把实例标为暂停，连接任务继续重试握手。
                    Err(DriverError::Paused(_)) => return Ok(()),
                    // 所属节点不可用：查不到沙箱，保留实例当前状态，等节点回来（18）。
                    Err(e) if e.is_node_offline() => {
                        tracing::warn!(instance = %inst.id, "启动核对跳过：{e}");
                        return Ok(());
                    }
                    Err(e) => {
                        self.store
                            .set_state(&inst.id, "error", Some(&e.to_string()))?;
                        return Ok(());
                    }
                    Ok(false) => {}
                }
            }
            self.store.settle_jobs(&inst.id)?;
            // 从来没有启动成功过，就还是第一次启动。
            let first = self.store.booted_epoch(&inst.id)?.is_none();
            let how = Boot {
                reason: match self.host_rebooted(inst)? {
                    _ if first => "first_start",
                    Some(false) => "init_crash",
                    _ => "host_reboot",
                },
                reset: first,
                auto: true,
            };
            if let Err(e) = self.boot(inst, how).await {
                tracing::warn!(instance = %inst.id, "恢复启动失败：{e}");
            }
        } else {
            // 停用的实例：停机可能在保存意图之后、沙箱停止之前中断，旧沙箱仍在
            // 运行，再次启动时会有两代访问同一工作区。先核对并清理。
            if let Some(rid) = inst.runtime_id.as_deref()
                && inst.epoch > 0
                && let Err(e) = self.sup.reap(&inst.id, rid).await
            {
                // 节点还没连上：实例保持停用，节点回来后再核对（`reconcile_node`）。不改状态，
                // 否则每次重启服务，远程节点上停用的实例都会报一次“需要处理”。
                if e.is_node_offline() {
                    tracing::info!(instance = %inst.id, "启动核对跳过：{e}");
                    return Ok(());
                }
                tracing::warn!(instance = %inst.id, "停用实例的旧沙箱无法清理：{e}");
                let msg = format!("停用实例的旧沙箱无法清理：{e}");
                self.store.set_state(&inst.id, "error", Some(&msg))?;
                return Ok(());
            }
            if inst.state != "stopped" {
                self.store.settle_jobs(&inst.id)?;
                self.store.set_state(&inst.id, "stopped", None)?;
                self.store.clear_error(&inst.id)?;
            }
        }
        Ok(())
    }

    /// 节点会话建立、第一次上报入库后核对这个节点上的实例（18）。节点报告的代次高于
    /// 记录时按现场不明暂停，不接回、不清理、不启动。
    pub async fn reconcile_node(self: &Arc<Self>, node: &str) -> anyhow::Result<()> {
        let mut ids = self.store.list_instances(false)?;
        ids.retain(|i| i.node_id == node);
        // 正在操作的放到最后，不让其他实例等它。
        let (free, busy): (Vec<_>, Vec<_>) = ids
            .into_iter()
            .map(|i| i.id)
            .partition(|id| self.turn(id).try_lock().is_ok());
        for id in free.into_iter().chain(busy) {
            let turn = self.turn(&id);
            let _turn = turn.lock().await;
            // 等待期间操作可能已经启动、停止或归档了它。
            let inst = self.store.get_instance(&id)?;
            if inst.archived || inst.node_id != node || self.sup.is_alive(&id) {
                continue;
            }
            let reset = self
                .deferred_resets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(e) = self.store.reported_epoch(node, &inst.id)
                && let Some(why) = self.pause_newer(&inst, "节点上", e)?
            {
                if let Some(op) = reset {
                    self.store.finish_operation(&op, false, None, Some(&why))?;
                }
                continue;
            }
            if let Some(op) = reset {
                self.continue_reset(&op).await;
            } else {
                self.reconcile_one(&inst).await?;
            }
        }
        Ok(())
    }

    /// 处理驱动事件：沙箱意外退出时提交一次恢复操作。
    pub fn listen(self: &Arc<Self>, mut rx: mpsc::UnboundedReceiver<SupEvent>) {
        let this = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SupEvent::Exited { instance, epoch } => {
                        let key = format!("recover-{epoch}");
                        let actor = format!("system:{instance}");
                        match this.submit(
                            &instance,
                            "recover",
                            &actor,
                            &key,
                            json!({"epoch": epoch}),
                        ) {
                            Ok(_) => tracing::warn!(instance, epoch, "沙箱意外退出，正在恢复"),
                            Err(OpConflict::InFlight(op)) => tracing::info!(
                                instance,
                                epoch,
                                "沙箱退出，已有操作 {} 在途，不自动恢复",
                                op.kind
                            ),
                            Err(OpConflict::Store(e)) => {
                                tracing::warn!(instance, epoch, "提交恢复操作失败：{e}")
                            }
                            Err(OpConflict::KeyReused(_)) => {
                                tracing::warn!(instance, epoch, "恢复操作的键已被占用")
                            }
                        }
                    }
                }
            }
        });
    }

    /// 管理员取消作业（16）：经驱动取消，然后写一条不单独唤醒模型的系统事件。
    pub async fn cancel_job(&self, instance: &str, job_id: &str) -> Result<i64, CancelError> {
        let job = self.store.get_job(instance, job_id)?;
        if job.state != "running" {
            return Err(CancelError::NotRunning);
        }
        if !self.sup.is_alive(instance) {
            return Err(CancelError::InstanceStopped);
        }
        self.sup
            .cancel_job(instance, job_id)
            .await
            .map_err(|e| CancelError::Driver(e.to_string()))?;
        Ok(self.store.cancel_job_by_admin(instance, job_id)?)
    }

    pub fn wake(&self, instance: &str, inbound: &crate::store::Inbound, source: &str, body: &str) {
        self.sup.wake(instance, inbound, source, body);
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Notice> {
        self.store.subscribe()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CancelError {
    #[error("作业不在运行")]
    NotRunning,
    #[error("实例未运行")]
    InstanceStopped,
    #[error("{0}")]
    Driver(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::supervisor::launcher::{BridgeIo, Launched, Launcher, SandboxState};
    use crate::supervisor::{CallReply, HostApi, SandboxSupervisor, Stats};
    use crate::testutil::fixture;

    #[test]
    fn resets_cannot_take_all_recovery_slots() {
        let (ordinary, reset) = recovery_slots(false, false);
        assert!(ordinary > 0 && reset > 0);
        assert_eq!(ordinary + reset, RECONCILE_PARALLEL);
        assert_eq!(recovery_slots(false, true).0, RECONCILE_PARALLEL);
        assert_eq!(recovery_slots(true, false).1, RECONCILE_PARALLEL);
    }

    /// 只记沙箱状态的假启动器。
    #[derive(Default)]
    struct FakeLauncher {
        sandboxes: Mutex<HashMap<String, SandboxState>>,
        /// 设置时 bridge 先输出这个文件里的帧，然后保持打开。
        frames: Mutex<Option<std::path::PathBuf>>,
        /// Hold state inspection of one sandbox until the test releases it.
        state_gate: Mutex<Option<(String, Arc<tokio::sync::Semaphore>)>>,
        /// 设置时清理沙箱会删掉这个数据目录里的 bundle，与真实启动器一样。
        data_dir: Mutex<Option<std::path::PathBuf>>,
        /// 设置时与虚拟机一样：收到通知后不马上退出，自己退出之后再通知会报错。
        slow_exit: std::sync::atomic::AtomicBool,
        /// 正在启动的个数、同时启动的最大个数、总次数。启动耗时 100 毫秒，然后失败。
        launches: Mutex<(u32, u32, u32)>,
        /// 设置时启动成功，过这么久才能连上。
        ready_after: Mutex<Option<Duration>>,
        up_since: Mutex<Option<std::time::Instant>>,
        /// 设置时与真实启动器一样按 boot id 区分宿主重启。
        real: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Launcher for FakeLauncher {
        fn name(&self) -> &'static str {
            match self.real.load(std::sync::atomic::Ordering::SeqCst) {
                true => "real",
                false => "fake",
            }
        }
        fn problem(&self) -> Option<String> {
            None
        }
        async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
            {
                let mut n = self.launches.lock().unwrap();
                n.0 += 1;
                n.1 = n.1.max(n.0);
                n.2 += 1;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.launches.lock().unwrap().0 -= 1;
            if self.ready_after.lock().unwrap().is_some() {
                *self.up_since.lock().unwrap() = Some(std::time::Instant::now());
                let mut g = self.sandboxes.lock().unwrap();
                g.insert(req.runtime_id.clone(), SandboxState::Running);
                return Ok(Launched::default());
            }
            Err(DriverError::Failed("not in this test".into()))
        }
        async fn bridge(&self, _i: &str, rid: &str) -> Result<BridgeIo, DriverError> {
            let wait = *self.ready_after.lock().unwrap();
            let up = self.up_since.lock().unwrap().map(|t| t.elapsed());
            if let (Some(wait), Some(up)) = (wait, up) {
                if up < wait {
                    return Err(DriverError::Unavailable("still booting".into()));
                }
                let hello = crate::protocol::Msg::HelloOk {
                    version: crate::protocol::VERSION_MAX,
                    epoch: rid.rsplit_once("-e").unwrap().1.parse().unwrap(),
                };
                let mut cmd = tokio::process::Command::new("sh");
                let path = std::env::temp_dir().join(format!("hello-{rid}"));
                let frame = crate::protocol::Frame::new(hello).encode().unwrap();
                std::fs::write(&path, frame).unwrap();
                cmd.arg("-c")
                    .arg("cat \"$0\"; rm \"$0\"; exec sleep 60")
                    .arg(path);
                return BridgeIo::spawn(cmd);
            }
            let Some(path) = self.frames.lock().unwrap().clone() else {
                return Err(DriverError::Unavailable("no bridge".into()));
            };
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("cat \"$0\"; exec sleep 60").arg(path);
            BridgeIo::spawn(cmd)
        }
        async fn state(&self, runtime_id: &str) -> SandboxState {
            let gate = self.state_gate.lock().unwrap().clone();
            if let Some((id, gate)) = gate
                && id == runtime_id
            {
                gate.acquire().await.unwrap().forget();
            }
            self.sandboxes
                .lock()
                .unwrap()
                .get(runtime_id)
                .copied()
                .unwrap_or(SandboxState::Missing)
        }
        async fn kill(&self, runtime_id: &str, _force: bool) -> Result<(), DriverError> {
            let slow = self.slow_exit.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(s) = self.sandboxes.lock().unwrap().get_mut(runtime_id) {
                match (slow, *s) {
                    (true, SandboxState::Running) => return Ok(()),
                    (true, _) => return Err(DriverError::Failed("Connection refused".into())),
                    _ => {}
                }
                *s = SandboxState::Stopped;
            }
            Ok(())
        }
        async fn destroy(&self, instance: &str, runtime_id: &str) {
            self.sandboxes.lock().unwrap().remove(runtime_id);
            if let Some(d) = self.data_dir.lock().unwrap().as_ref() {
                let _ = std::fs::remove_dir_all(bundle(d, instance, runtime_id));
            }
        }
        async fn stats(&self, _runtime_id: &str) -> Option<Stats> {
            None
        }
    }

    fn bundle(data_dir: &std::path::Path, instance: &str, runtime_id: &str) -> std::path::PathBuf {
        data_dir
            .join("instances")
            .join(instance)
            .join("bundles")
            .join(runtime_id)
    }

    /// 数据库回退后的本机现场：第 `epoch` 代的沙箱仍在运行，数据库里没有它。
    fn left_running(
        fx: &crate::testutil::Fixture,
        epoch: i64,
    ) -> (Arc<FakeLauncher>, Arc<Lifecycle>, String) {
        let launcher = Arc::new(FakeLauncher::default());
        *launcher.data_dir.lock().unwrap() = Some(fx.dir.path().to_path_buf());
        let rid = format!("aos-{}-e{epoch}", fx.id);
        std::fs::create_dir_all(bundle(fx.dir.path(), &fx.id, &rid)).unwrap();
        launcher
            .sandboxes
            .lock()
            .unwrap()
            .insert(rid.clone(), SandboxState::Running);
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            Duration::from_secs(4),
        );
        let lc = Lifecycle::new(fx.store.clone(), sup, Duration::from_secs(5));
        (launcher, lc, rid)
    }

    fn lifecycle(
        fx: &crate::testutil::Fixture,
        ready_timeout: Duration,
    ) -> (Arc<FakeLauncher>, Arc<Lifecycle>) {
        let launcher = Arc::new(FakeLauncher::default());
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            ready_timeout,
        );
        let lc = Lifecycle::new(fx.store.clone(), sup, Duration::from_secs(5));
        (launcher, lc)
    }

    async fn until(fx: &crate::testutil::Fixture, what: &str, f: impl Fn(&Instance) -> bool) {
        for _ in 0..600 {
            if f(&fx.store.get_instance(&fx.id).unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let i = fx.store.get_instance(&fx.id).unwrap();
        panic!("没有等到 {what}：{} {:?}", i.state, i.last_error);
    }

    /// 没有人等结果的启动失败后自动再试，一共三次。之间状态是启动中，不提醒管理员；都失败后
    /// 才进入 `error` 并提醒一次。
    #[tokio::test]
    async fn unattended_boot_is_retried_before_giving_up() {
        let fx = fixture();
        let mgr = fx.manager();
        let (launcher, lc) = lifecycle(&fx, Duration::from_secs(1));
        lc.reconcile().await.unwrap();
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "starting");
        let why = inst.last_error.unwrap();
        assert!(why.starts_with("第 1 次启动没有成功：not in this test"));
        assert!(fx.notices(&mgr).is_empty());
        until(&fx, "放弃", |i| i.state == "error").await;
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.last_error.as_deref(), Some("not in this test"));
        assert_eq!(launcher.launches.lock().unwrap().2, BOOT_TRIES);
        assert_eq!(fx.notices(&mgr).len(), 1);
        tokio::time::sleep(BOOT_RETRY_DELAY * 3).await;
        assert_eq!(launcher.launches.lock().unwrap().2, BOOT_TRIES);
    }

    /// 管理员点的启动只试一次。等着重试时管理员停止了实例，就不再启动它。
    #[tokio::test]
    async fn operator_starts_once_and_stops_the_retries() {
        let fx = fixture();
        let (launcher, lc) = lifecycle(&fx, Duration::from_secs(1));
        assert_eq!(finished(&lc, &fx.id, "start", "s1").await.phase, "failed");
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "error");
        tokio::time::sleep(BOOT_RETRY_DELAY * 3).await;
        assert_eq!(launcher.launches.lock().unwrap().2, 1);

        lc.reconcile().await.unwrap();
        assert_eq!(launcher.launches.lock().unwrap().2, 2);
        assert_eq!(finished(&lc, &fx.id, "stop", "s2").await.phase, "succeeded");
        tokio::time::sleep(BOOT_RETRY_DELAY * 3).await;
        assert_eq!(launcher.launches.lock().unwrap().2, 2);
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopped");
    }

    /// 机器慢：第一次等两倍时限没有就绪，第二次等四倍，就等到了。
    #[tokio::test]
    async fn slow_host_is_ready_on_the_second_try() {
        let fx = fixture();
        let (launcher, lc) = lifecycle(&fx, Duration::from_secs(1));
        *launcher.ready_after.lock().unwrap() = Some(Duration::from_millis(2500));
        lc.reconcile().await.unwrap();
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "starting");
        let why = inst.last_error.unwrap();
        assert!(why.contains("等了 2 秒"), "{why}");
        assert!(why.contains("ready_timeout_secs"), "{why}");
        until(&fx, "就绪", |i| i.state == "waiting").await;
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!((inst.last_error, inst.epoch), (None, fx.epoch + 2));
        assert_eq!(launcher.launches.lock().unwrap().2, 2);
    }

    fn boot_reason(fx: &crate::testutil::Fixture, id: &str) -> Value {
        let body: String = fx
            .store
            .conn()
            .query_row(
                "SELECT body FROM events WHERE instance_id=?1 AND source='system.booted'
                 ORDER BY seq DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&body).unwrap()
    }

    /// 宿主重启后先把实例标为启动中，再在后台启动；这时已经可以提交操作，两边不会各启动一次。
    /// 从来没有启动成功过的实例仍按第一次启动。
    #[tokio::test]
    async fn operations_are_accepted_while_reconciling() {
        let fx = fixture();
        let (launcher, lc) = lifecycle(&fx, Duration::from_secs(5));
        launcher
            .real
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *launcher.ready_after.lock().unwrap() = Some(Duration::ZERO);
        fx.store.set_boot_id(&fx.id, Some("another boot")).unwrap();
        let fresh = fx.manager();
        fx.store.set_enabled(&fresh, true).unwrap();

        let plan = lc.begin_reconcile().unwrap();
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "starting");
        let (op, _) = lc
            .submit(&fx.id, "start", "admin", "s1", json!({}))
            .unwrap();
        lc.finish_reconcile(plan).await.unwrap();
        for _ in 0..200 {
            if fx.store.get_operation(&op.id).unwrap().phase == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(fx.store.get_operation(&op.id).unwrap().phase, "succeeded");
        assert_eq!(
            fx.store.get_instance(&fx.id).unwrap().epoch,
            fx.epoch + 1,
            "started twice"
        );
        let boot = boot_reason(&fx, &fresh);
        assert_eq!(boot["reason"], "first_start", "{boot}");
        assert_eq!(boot["system_kept"], false);
        assert_eq!(launcher.launches.lock().unwrap().2, 2);
    }

    async fn finished(lc: &Arc<Lifecycle>, id: &str, kind: &str, key: &str) -> Operation {
        let (op, _) = lc.submit(id, kind, "admin", key, json!({})).unwrap();
        for _ in 0..400 {
            let op = lc.store.get_operation(&op.id).unwrap();
            if op.phase == "succeeded" || op.phase == "failed" {
                return op;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("操作 {kind} 没有结束");
    }

    /// 停止超时后沙箱才自己退出：原来的操作接着做完，不停在 `stopping`。期间再点一次停止，
    /// 沙箱已经不在了也算成功。
    #[tokio::test]
    async fn stop_finishes_when_the_sandbox_exits_late() {
        for (kind, again) in [("stop", false), ("archive", false), ("stop", true)] {
            let fx = fixture();
            let launcher = Arc::new(FakeLauncher::default());
            let set = |s| {
                launcher
                    .sandboxes
                    .lock()
                    .unwrap()
                    .insert(fx.runtime_id.clone(), s)
            };
            set(SandboxState::Running);
            launcher
                .slow_exit
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let (tx, _rx) = mpsc::unbounded_channel();
            let sup = SandboxSupervisor::new(
                fx.store.clone(),
                launcher.clone(),
                Arc::new(NoApi),
                tx,
                Duration::from_millis(100),
            );
            let _ = sup.adopt(&fx.id, fx.epoch, &fx.runtime_id).await;
            assert!(sup.is_alive(&fx.id));
            let lc = Lifecycle::new(fx.store.clone(), sup.clone(), Duration::from_millis(300));

            let op = finished(&lc, &fx.id, kind, "k1").await;
            assert_eq!(op.error.as_deref(), Some("stop_timed_out"));
            assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopping");

            set(SandboxState::Stopped);
            if again {
                let op = finished(&lc, &fx.id, kind, "k2").await;
                assert_eq!(op.phase, "succeeded", "{:?}", op.error);
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let done = |i: &Instance| i.state == "stopped" && i.archived == (kind == "archive");
            while !done(&fx.store.get_instance(&fx.id).unwrap()) {
                assert!(tokio::time::Instant::now() < deadline, "{kind} 没有做完");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!sup.is_alive(&fx.id));
            assert!(launcher.sandboxes.lock().unwrap().is_empty(), "已清理");
            // 管理员已经处理过的，不再自动重复一次。
            tokio::time::sleep(EXIT_POLL + Duration::from_millis(500)).await;
            let resumed = fx
                .store
                .operation_by_key(&format!("system:{}", fx.id), &format!("resume-{}", op.id))
                .unwrap();
            assert_eq!(resumed.is_some(), !again);
        }
    }

    struct NoApi;

    #[async_trait]
    impl HostApi for NoApi {
        async fn call(
            &self,
            _i: &str,
            _e: i64,
            _j: Option<String>,
            _a: Vec<String>,
            _s: Vec<u8>,
        ) -> CallReply {
            CallReply::err(1, "unused")
        }
    }

    /// 节点刚连上时核对要启动实例，管理员同时点了启动：两边不能同时启动。
    #[tokio::test]
    async fn reconcile_and_operations_take_turns() {
        for operation_first in [false, true] {
            let fx = fixture();
            let launcher = Arc::new(FakeLauncher::default());
            let (tx, _rx) = mpsc::unbounded_channel();
            let sup = SandboxSupervisor::new(
                fx.store.clone(),
                launcher.clone(),
                Arc::new(NoApi),
                tx,
                Duration::from_secs(4),
            );
            let lc = Lifecycle::new(fx.store.clone(), sup, Duration::from_secs(5));
            let node = crate::supervisor::nodes::LOCAL;
            let reconcile = {
                let lc = lc.clone();
                async move {
                    if operation_first {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                    lc.reconcile_node(node).await.unwrap();
                }
            };
            let operation = async {
                if !operation_first {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                finished(&lc, &fx.id, "start", "k-start").await
            };
            let (_, op) = tokio::join!(reconcile, operation);
            assert_eq!(op.phase, "failed", "这里的启动总是失败");
            let (now, most, total) = *launcher.launches.lock().unwrap();
            assert_eq!((now, most, total), (0, 1, 2), "{operation_first}");
        }
    }

    /// 审查 P1：停机保存了 `enabled=false` 之后、沙箱停止之前服务退出，重启核对要
    /// 停掉并清理仍在运行的旧沙箱，不能只把状态改成 `stopped`。
    #[tokio::test]
    async fn reconcile_reaps_sandbox_of_disabled_instance() {
        let fx = fixture();
        fx.store.set_enabled(&fx.id, false).unwrap();
        fx.store.set_state(&fx.id, "stopping", None).unwrap();
        fx.store
            .job_started(&fx.id, "j1", "job", "sleep 999")
            .unwrap();
        let launcher = Arc::new(FakeLauncher::default());
        launcher
            .sandboxes
            .lock()
            .unwrap()
            .insert(fx.runtime_id.clone(), SandboxState::Running);
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            Duration::from_secs(4),
        );
        let lc = Lifecycle::new(fx.store.clone(), sup, Duration::from_secs(5));
        lc.reconcile().await.unwrap();
        assert_eq!(
            launcher.state(&fx.runtime_id).await,
            SandboxState::Missing,
            "old sandbox of a disabled instance left running"
        );
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "stopped");
        assert!(!inst.enabled);
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM jobs WHERE instance_id=?1 AND state='running'"),
            0
        );
    }

    /// 清理停在中途：沙箱已经删掉，本代的目录和网络还在。之后的核对接着清完。
    #[tokio::test]
    async fn reconcile_finishes_a_cleanup_cut_short() {
        let fx = fixture();
        fx.store.set_enabled(&fx.id, false).unwrap();
        fx.store.set_state(&fx.id, "stopping", None).unwrap();
        let (launcher, lc, rid) = left_running(&fx, fx.epoch);
        assert_eq!(rid, fx.runtime_id);
        launcher.sandboxes.lock().unwrap().clear();
        lc.reconcile().await.unwrap();
        assert!(!bundle(fx.dir.path(), &fx.id, &rid).exists());
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopped");
    }

    /// 数据库回退后（18）：核对只暂停，不动比记录新的沙箱；管理员停止时真正停掉它，
    /// 它用过的代次之后不再使用。
    #[tokio::test]
    async fn stop_ends_a_sandbox_newer_than_the_record() {
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "job", "sleep 999")
            .unwrap();
        let (launcher, lc, newer) = left_running(&fx, fx.epoch + 1);
        lc.reconcile().await.unwrap();
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "paused");
        assert_eq!(launcher.state(&newer).await, SandboxState::Running);

        let op = finished(&lc, &fx.id, "stop", "stop-1").await;
        assert_eq!(op.phase, "succeeded", "{:?}", op.error);
        assert_eq!(launcher.state(&newer).await, SandboxState::Missing);
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopped");
        // 已经确认过，再次核对不重新暂停。
        lc.reconcile().await.unwrap();
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopped");

        // 启动通知要列出的旧作业不因为记录改了代次而漏掉。
        assert_eq!(lc.interrupted_jobs(&fx.id).unwrap(), ["j1"]);
        // 假启动器不能启动，只看分配的代次。
        finished(&lc, &fx.id, "start", "start-1").await;
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().epoch, fx.epoch + 2);
    }

    /// 比记录新的沙箱暂时停不掉（节点离线）时停止失败，不报告已停止；停机意图已经保存，
    /// 现场恢复后的核对把它停掉。
    #[tokio::test]
    async fn failed_stop_of_a_newer_sandbox_is_finished_by_reconcile() {
        let fx = fixture();
        let (launcher, lc, newer) = left_running(&fx, fx.epoch + 1);
        lc.reconcile().await.unwrap();
        let set = |s| {
            launcher.sandboxes.lock().unwrap().insert(newer.clone(), s);
        };
        set(SandboxState::Unknown);
        let op = finished(&lc, &fx.id, "stop", "stop-1").await;
        assert_eq!(op.phase, "failed");
        assert!(op.error.unwrap().contains(&newer));
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "error");

        set(SandboxState::Running);
        lc.reconcile().await.unwrap();
        assert_eq!(launcher.state(&newer).await, SandboxState::Missing);
        assert_eq!(fx.store.get_instance(&fx.id).unwrap().state, "stopped");
    }

    /// 备份取自重建途中（14）：恢复后现场比这次重建的目标新，不继续重建，暂停等管理员。
    #[tokio::test]
    async fn interrupted_reset_older_than_the_site_pauses() {
        let fx = fixture();
        let (op, _) = fx
            .store
            .create_operation("admin", &fx.id, "reset", "r1", &json!({}))
            .unwrap();
        fx.store.set_operation_phase(&op, "starting").unwrap();
        fx.store.set_state(&fx.id, "starting", None).unwrap();
        let (launcher, lc, newer) = left_running(&fx, fx.epoch + 2);
        lc.reconcile().await.unwrap();
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "paused", "{:?}", inst.last_error);
        assert_eq!(inst.epoch, fx.epoch);
        assert_eq!(launcher.state(&newer).await, SandboxState::Running);
        assert_eq!(fx.store.get_operation(&op.id).unwrap().phase, "failed");
    }

    #[tokio::test]
    async fn ordinary_recovery_progresses_while_reset_is_stalled() {
        let fx = fixture();
        let other = fx.manager();
        fx.store.set_enabled(&other, false).unwrap();
        fx.store.set_state(&other, "stopping", None).unwrap();
        let (op, created) = fx
            .store
            .create_operation("admin", &fx.id, "reset", "r1", &json!({}))
            .unwrap();
        assert!(created);
        fx.store.set_operation_phase(&op, "stopping").unwrap();
        fx.store.set_state(&fx.id, "resetting", None).unwrap();
        let launcher = Arc::new(FakeLauncher::default());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *launcher.state_gate.lock().unwrap() = Some((fx.runtime_id.clone(), gate.clone()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            Duration::from_secs(4),
        );
        let lc = Lifecycle::new(fx.store.clone(), sup, Duration::from_secs(5));
        let recovery = tokio::spawn(async move { lc.reconcile().await });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if fx.store.get_instance(&other).unwrap().state == "stopped" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ordinary instance cannot wait for a stalled reset");
        assert!(!recovery.is_finished());
        *launcher.state_gate.lock().unwrap() = None;
        gate.add_permits(1);
        recovery.await.unwrap().unwrap();
    }

    fn frames_file(
        dir: &std::path::Path,
        name: &str,
        msg: crate::protocol::Msg,
    ) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, crate::protocol::Frame::new(msg).encode().unwrap()).unwrap();
        path
    }

    /// 暂停（runtime.md）：接回的沙箱拒绝握手时实例进入 `paused`，原因含双方协议
    /// 范围并唤醒管理 Agent；之后握手成功自动恢复为 `waiting`，写一条不唤醒的事件。
    #[tokio::test]
    async fn adopt_refused_handshake_pauses_and_resumes() {
        use crate::protocol::Msg;
        let fx = fixture();
        let mgr = fx.manager();
        let launcher = Arc::new(FakeLauncher::default());
        launcher
            .sandboxes
            .lock()
            .unwrap()
            .insert(fx.runtime_id.clone(), SandboxState::Running);
        let refuse = Msg::HelloErr {
            reason: "没有共同的协议版本".into(),
            min: 9,
            max: 9,
        };
        *launcher.frames.lock().unwrap() = Some(frames_file(fx.dir.path(), "refuse", refuse));
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            Duration::from_secs(4),
        );
        let lc = Lifecycle::new(fx.store.clone(), sup.clone(), Duration::from_secs(5));
        lc.reconcile().await.unwrap();

        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "paused");
        assert_eq!(inst.epoch, fx.epoch, "paused instance was rebooted");
        let why = inst.last_error.unwrap();
        assert!(
            why.starts_with("没有共同的协议版本（daemon 9–9，宿主 "),
            "{why}"
        );
        assert!(why.ends_with("，重启实例后换用当前工具"), "{why}");
        assert!(sup.is_alive(&fx.id), "link kept for retries");
        assert_eq!(sup.stats(&fx.id).unwrap().protocol, None);
        let notes = fx.notices(&mgr);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0]
                .0
                .contains(&format!("{} paused: 没有共同的协议版本", fx.id))
        );
        assert!(notes[0].1, "pause wakes the manager");

        // daemon 升级后握手成功。
        let ok = Msg::HelloOk {
            version: crate::protocol::VERSION_MAX,
            epoch: fx.epoch,
        };
        *launcher.frames.lock().unwrap() = Some(frames_file(fx.dir.path(), "ok", ok));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while fx.store.get_instance(&fx.id).unwrap().state == "paused" {
            assert!(tokio::time::Instant::now() < deadline, "never resumed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "waiting");
        assert_eq!(inst.last_error, None);
        // 宿主按连接记下协商出的版本，管理页从 stats 读取（A23）。
        assert_eq!(
            sup.stats(&fx.id).unwrap().protocol,
            Some(crate::protocol::VERSION_MAX)
        );
        let notes = fx.notices(&mgr);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[1].0.ends_with(&format!("{} resumed", fx.id)));
        assert!(!notes[1].1, "resume does not wake");
    }

    /// daemon 回了宿主范围之外的版本：按协议错误断开，接回的实例暂停（runtime.md 帧协议）。
    #[tokio::test]
    async fn adopt_with_unsupported_version_pauses() {
        use crate::protocol::Msg;
        let fx = fixture();
        let _mgr = fx.manager();
        let launcher = Arc::new(FakeLauncher::default());
        launcher
            .sandboxes
            .lock()
            .unwrap()
            .insert(fx.runtime_id.clone(), SandboxState::Running);
        let bad = Msg::HelloOk {
            version: crate::protocol::VERSION_MAX + 1,
            epoch: fx.epoch,
        };
        *launcher.frames.lock().unwrap() = Some(frames_file(fx.dir.path(), "bad", bad));
        let (tx, _rx) = mpsc::unbounded_channel();
        let sup = SandboxSupervisor::new(
            fx.store.clone(),
            launcher.clone(),
            Arc::new(NoApi),
            tx,
            Duration::from_secs(4),
        );
        let lc = Lifecycle::new(fx.store.clone(), sup.clone(), Duration::from_secs(5));
        lc.reconcile().await.unwrap();
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.state, "paused");
        let why = inst.last_error.unwrap();
        assert!(why.contains("宿主不支持的协议版本"), "{why}");
        assert_eq!(sup.stats(&fx.id).unwrap().protocol, None);
    }

    /// 只有循环状态能被模型循环暂停；恢复只认 `paused` 和给定代次。
    #[tokio::test]
    async fn pause_and_resume_guards() {
        let fx = fixture();
        let _mgr = fx.manager();
        assert!(!fx.store.resume_paused(&fx.id, None).unwrap(), "not paused");
        assert!(
            !fx.store.pause_loop(&fx.id, fx.epoch + 1, "x").unwrap(),
            "old epoch"
        );
        assert!(
            fx.store
                .pause_loop(&fx.id, fx.epoch, "Codex 核对失败：x")
                .unwrap()
        );
        assert!(
            !fx.store.pause_loop(&fx.id, fx.epoch, "y").unwrap(),
            "already paused"
        );
        let inst = fx.store.get_instance(&fx.id).unwrap();
        assert_eq!(inst.last_error.as_deref(), Some("Codex 核对失败：x"));
        assert!(inst.is_up() && !inst.is_running());
        assert!(!fx.store.resume_paused(&fx.id, Some(fx.epoch + 1)).unwrap());
        assert!(fx.store.resume_paused(&fx.id, Some(fx.epoch)).unwrap());
        fx.store.set_state(&fx.id, "stopped", None).unwrap();
        assert!(
            !fx.store.pause_loop(&fx.id, fx.epoch, "z").unwrap(),
            "stopped"
        );
    }
}
