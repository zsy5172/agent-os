//! L2 受管子会话（13）：实例内 `agent backend` 命令，以及每个子会话在宿主上的驱动任务。
//!
//! 命令只写数据库、返回结果；驱动任务绑定线程，按顺序派发请求，收到终态后结算
//! （终态事件与父实例通知在 [`Store::settle`]）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::backend::codex::account::Conn;
use crate::backend::codex::binding::{self, BindError, Env};
use crate::backend::codex::proto::{self, Messages, TurnInfo};
use crate::backend::codex::{Hub, WORKSPACE, instructions};
use crate::backend::jsonrpc::{Notification, RpcError};
use crate::store::{Store, StoreError};
use crate::supervisor::CallReply;
use crate::util::random_id;

use super::store_backend::{BackendRequest, BackendSession, NewSession};

/// `agent backend events` 每次最多输出的条数。
pub const EVENTS_LIMIT: i64 = 200;
/// `agent backend interrupt` 等终态的时间。
const INTERRUPT_WAIT: Duration = Duration::from_secs(30);
/// 派发与追加的回执等待时间。
const RPC_WAIT: Duration = Duration::from_secs(60);
/// 等通知时定时检查会话的间隔。
const TICK: Duration = Duration::from_secs(1);
/// 绑定前等账号进程就绪的时间。
const CONN_WAIT: Duration = Duration::from_secs(2);
/// 能力列表（`list`、`status` 输出）。
const CAPABILITIES: &str = "steer interrupt resume";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 子会话的命令与驱动任务。
pub struct Subs {
    store: Arc<Store>,
    hub: Arc<Hub>,
    peer_limit: i64,
    tasks: Mutex<HashMap<i64, Driver>>,
}

struct Driver {
    task: tokio::task::JoinHandle<()>,
    // 新输入可能正好在最后一次空队列检查与驱动退出之间到达。
    kicked: bool,
}

impl Subs {
    pub fn new(store: Arc<Store>, hub: Arc<Hub>, peer_limit: i64) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            peer_limit,
            tasks: Mutex::new(HashMap::new()),
        })
    }

    /// 服务启动时为所有未结束的子会话启动驱动（代次已变的会标为 `detached`）。
    pub fn start_all(self: &Arc<Self>) {
        match self.store.live_sub_sessions() {
            Ok(ids) => ids.into_iter().for_each(|id| self.kick(id)),
            Err(e) => tracing::warn!("无法读取子会话：{e}"),
        }
    }

    /// 确保子会话有一个驱动任务在跑。
    pub fn kick(self: &Arc<Self>, session: i64) {
        let mut tasks = lock(&self.tasks);
        tasks.retain(|_, driver| !driver.task.is_finished());
        if let Some(driver) = tasks.get_mut(&session) {
            driver.kicked = true;
            return;
        }
        let this = self.clone();
        tasks.insert(
            session,
            Driver {
                task: tokio::spawn(async move { this.drive(session).await }),
                kicked: false,
            },
        );
    }

    // ---- 命令 ----

    pub async fn command(
        self: &Arc<Self>,
        instance: &str,
        args: &[&str],
        stdin: &[u8],
    ) -> CallReply {
        let r = match args {
            ["list"] => self.list(instance),
            ["start", "codex", rest @ ..] => self.start(instance, rest, stdin),
            ["start", other, ..] => Err((1, format!("没有后端 {other}；见 agent backend list"))),
            ["status", s] => self.status(instance, s),
            ["send", s] => self.send(instance, s, stdin, false).await,
            ["send", s, "--steer"] | ["send", "--steer", s] => {
                self.send(instance, s, stdin, true).await
            }
            ["events", s] => self.events(instance, s, 0),
            ["events", s, "--after", k] => match k.parse() {
                Ok(k) => self.events(instance, s, k),
                Err(_) => Err((2, "--after 需要事件序号".into())),
            },
            ["interrupt", s] => self.interrupt(instance, s).await,
            ["resume", s] => self.resume(instance, s),
            ["close", s] => self.close(instance, s),
            _ => Err((
                2,
                format!("未知命令 agent backend {}；见 agent help", args.join(" ")),
            )),
        };
        match r {
            Ok(out) => CallReply::ok(out),
            Err((code, msg)) => CallReply::err(code, format!("agent: {msg}\n")),
        }
    }

    fn list(&self, instance: &str) -> Result<String, (i32, String)> {
        let inst = self.store.get_instance(instance).map_err(internal)?;
        let Some(account) = inst.codex_account else {
            return Ok(
                "这个实例没有设置 Codex 账号，不能用 agent backend start。请管理员在实例设置里选一个账号\n"
                    .into(),
            );
        };
        let status = self
            .store
            .codex_account(&account)
            .map(|a| a.status)
            .unwrap_or_else(|_| "missing".into());
        Ok(format!(
            "codex {} account {account} {status} capabilities {CAPABILITIES}\n",
            self.hub.version()
        ))
    }

    fn start(
        self: &Arc<Self>,
        instance: &str,
        args: &[&str],
        stdin: &[u8],
    ) -> Result<String, (i32, String)> {
        let cwd = match args {
            [] => WORKSPACE,
            ["--cwd", dir] if dir.starts_with('/') => dir,
            ["--cwd", _] => return Err((2, "--cwd 需要绝对路径".into())),
            _ => return Err((2, "用法：agent backend start codex [--cwd DIR]".into())),
        };
        let task = text(stdin)?;
        let inst = self.store.get_instance(instance).map_err(internal)?;
        let account = inst
            .codex_account
            .clone()
            .ok_or((1, "实例没有设置 Codex 账号".to_string()))?;
        let acct = self.store.codex_account(&account).map_err(internal)?;
        if acct.status != "ready" {
            return Err((1, format!("Codex 账号 {account} 未就绪（{}）", acct.status)));
        }
        let parent = self
            .store
            .main_backend_session(instance)
            .map_err(internal)?
            .map(|s| s.id);
        let instr = instructions::developer_instructions(&inst, "sub");
        let sha = instructions::digest(&instr);
        let s = self
            .store
            .create_backend_session(&NewSession {
                instance,
                role: "sub",
                parent,
                backend: "codex",
                version: self.hub.version(),
                account: Some(&account),
                identity: acct.identity.as_ref(),
                cwd,
                epoch: inst.epoch,
                instructions_sha: Some(&sha),
                handoff_summary: None,
            })
            .map_err(internal)?;
        self.store
            .queue_sub_request(s.id, inst.epoch, &task)
            .map_err(internal)?;
        self.kick(s.id);
        Ok(format!("{}\n", s.label()))
    }

    /// 调用方实例自己的子会话。
    fn own(&self, instance: &str, label: &str) -> Result<BackendSession, (i32, String)> {
        let missing = || (1, format!("没有会话 {label}"));
        let id: i64 = label
            .strip_prefix('s')
            .and_then(|n| n.parse().ok())
            .ok_or_else(missing)?;
        match self.store.backend_session(id) {
            Ok(s) if s.instance_id == instance && s.role == "sub" => Ok(s),
            Ok(_) | Err(StoreError::NotFound) => Err(missing()),
            Err(e) => Err(internal(e)),
        }
    }

    /// 会话可以接收输入：未关闭，代次与实例一致（或已 `resume`）。
    fn usable(&self, s: &BackendSession) -> Result<(), (i32, String)> {
        match s.status.as_str() {
            "closed" | "closing" | "handed_off" => {
                return Err((1, format!("会话 {} 已关闭", s.label())));
            }
            "detached" | "blocked" => {
                return Err((
                    1,
                    format!(
                        "会话 {} 为 {}，先运行 agent backend resume {}",
                        s.label(),
                        s.status,
                        s.label()
                    ),
                ));
            }
            _ => {}
        }
        let epoch = self
            .store
            .get_instance(&s.instance_id)
            .map_err(internal)?
            .epoch;
        if s.epoch != epoch {
            return Err((
                1,
                format!(
                    "会话 {} 属于上一次开机，先运行 agent backend resume {}",
                    s.label(),
                    s.label()
                ),
            ));
        }
        Ok(())
    }

    fn active(&self, s: &BackendSession) -> Result<Option<BackendRequest>, (i32, String)> {
        Ok(self
            .store
            .open_backend_requests(s.id)
            .map_err(internal)?
            .into_iter()
            .find(|r| r.phase != "pending"))
    }

    fn status(&self, instance: &str, label: &str) -> Result<String, (i32, String)> {
        let s = self.own(instance, label)?;
        let mut out = format!(
            "{} codex {} status {} cwd {}\n",
            s.label(),
            s.backend_version,
            s.status,
            s.cwd
        );
        let open = self.store.open_backend_requests(s.id).map_err(internal)?;
        match open.iter().find(|r| r.phase != "pending") {
            Some(r) => {
                out.push_str(&format!(
                    "request r{} {} turn {}\n",
                    r.id,
                    r.phase,
                    r.turn_id.as_deref().unwrap_or("-")
                ));
                if let Some((why, _)) = self.store.retrying(r.id).map_err(internal)? {
                    out.push_str(&format!("retrying {}\n", one_line(&why)));
                }
            }
            None => out.push_str("request none\n"),
        }
        let queued = open.iter().filter(|r| r.phase == "pending").count();
        if queued > 0 {
            out.push_str(&format!("queued {queued}\n"));
        }
        // 会话空闲时看不出上一回合怎样结束的，写明结果，不用再翻事件。
        let last = self
            .store
            .recent_backend_requests(s.id, 20)
            .map_err(internal)?
            .into_iter()
            .find(|r| r.kind == "turn" && !open.iter().any(|o| o.id == r.id));
        if let Some(r) = last {
            out.push_str(&format!("last r{} {}\n", r.id, r.phase));
        }
        out.push_str(&format!("capabilities {CAPABILITIES}\n"));
        Ok(out)
    }

    async fn send(
        self: &Arc<Self>,
        instance: &str,
        label: &str,
        stdin: &[u8],
        steer: bool,
    ) -> Result<String, (i32, String)> {
        let body = text(stdin)?;
        let s = self.own(instance, label)?;
        self.usable(&s)?;
        if !steer {
            let r = self
                .store
                .queue_sub_request(s.id, s.epoch, &body)
                .map_err(internal)?;
            self.kick(s.id);
            return Ok(format!("r{} queued\n", r.id));
        }
        let ended = || (1, format!("会话 {} 没有进行中的回合", s.label()));
        let req = self.active(&s)?.ok_or_else(ended)?;
        let turn = req.turn_id.clone().ok_or_else(ended)?;
        let (Some(account), Some(thread)) = (s.account.as_deref(), s.thread_id.as_deref()) else {
            return Err(ended());
        };
        let conn = self.hub.conn(account).map_err(|e| (1, e))?;
        let client = format!("{instance}:s{}:{}", s.id, random_id("t"));
        match conn
            .rpc
            .request(
                "turn/steer",
                proto::turn_steer(thread, &client, &body, &turn),
                RPC_WAIT,
            )
            .await
        {
            Ok(v) if v["turnId"].as_str() == Some(turn.as_str()) => {
                let _ = self.store.append_backend_event(
                    s.id,
                    Some(req.id),
                    "input",
                    Some(&turn),
                    None,
                    &json!({"text": body, "steer": true}),
                );
                Ok(format!("r{} steered\n", req.id))
            }
            Ok(_) | Err(RpcError::Remote { .. }) => Err(ended()),
            Err(e) => Err((1, format!("追加的结果未知：{e}"))),
        }
    }

    fn events(&self, instance: &str, label: &str, after: i64) -> Result<String, (i32, String)> {
        let s = self.own(instance, label)?;
        let (rows, first) = self
            .store
            .backend_events(s.id, None, after, EVENTS_LIMIT)
            .map_err(internal)?;
        let mut out = String::new();
        if let Some(first) = first
            && first > after.saturating_add(1)
        {
            out.push_str(&format!("[事件 {} 到 {} 已截断]\n", after + 1, first - 1));
        }
        let mut last = after;
        for e in &rows {
            last = e.seq;
            out.push_str(&format!("[{}] {}\n", e.seq, event_line(e)));
        }
        if rows.len() as i64 >= EVENTS_LIMIT {
            out.push_str(&format!(
                "[已显示 {EVENTS_LIMIT} 条，继续: agent backend events {} --after {last}]\n",
                s.label()
            ));
        }
        Ok(out)
    }

    async fn interrupt(&self, instance: &str, label: &str) -> Result<String, (i32, String)> {
        let s = self.own(instance, label)?;
        let Some(req) = self.active(&s)? else {
            return Err((1, format!("会话 {} 没有进行中的回合", s.label())));
        };
        if let (Some(turn), Some(account), Some(thread)) = (
            req.turn_id.as_deref(),
            s.account.as_deref(),
            s.thread_id.as_deref(),
        ) {
            let conn = self.hub.conn(account).map_err(|e| (1, e))?;
            self.store.mark_interrupt_sent(req.id).map_err(internal)?;
            conn.request(
                "turn/interrupt",
                json!({"threadId": thread, "turnId": turn}),
            )
            .await
            .map_err(|e| (1, format!("中断失败：{e}")))?;
        }
        let deadline = tokio::time::Instant::now() + INTERRUPT_WAIT;
        loop {
            let r = self.store.backend_request(req.id).map_err(internal)?;
            if super::store_backend::is_terminal(&r.phase) {
                return Ok(format!("r{} {}\n", r.id, r.phase));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(format!("r{} unknown\n", r.id));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn resume(self: &Arc<Self>, instance: &str, label: &str) -> Result<String, (i32, String)> {
        let s = self.own(instance, label)?;
        match s.status.as_str() {
            "closed" | "closing" | "handed_off" => {
                return Err((1, format!("会话 {} 已关闭，不能恢复", s.label())));
            }
            "idle" | "running" => {
                let epoch = self.store.get_instance(instance).map_err(internal)?.epoch;
                if s.epoch == epoch {
                    return Ok(format!("{} {}\n", s.label(), s.status));
                }
            }
            _ => {}
        }
        let inst = self.store.get_instance(instance).map_err(internal)?;
        if inst.codex_account.as_deref() != s.account.as_deref() {
            return Err((
                1,
                format!("实例的 Codex 账号已更换，会话 {} 不能恢复", s.label()),
            ));
        }
        let account = s.account.clone().unwrap_or_default();
        let acct = self.store.codex_account(&account).map_err(internal)?;
        if acct.status != "ready" {
            return Err((1, format!("Codex 账号 {account} 未就绪（{}）", acct.status)));
        }
        if let (Some(a), Some(b)) = (&s.account_identity, &acct.identity)
            && !proto::same_identity(a, b)
        {
            return Err((1, format!("账号身份已变化，会话 {} 不能恢复", s.label())));
        }
        self.store
            .rebind_sub_session(s.id, inst.epoch)
            .map_err(internal)?;
        self.kick(s.id);
        Ok(format!("{} idle\n", s.label()))
    }

    fn close(self: &Arc<Self>, instance: &str, label: &str) -> Result<String, (i32, String)> {
        let s = self.own(instance, label)?;
        match s.status.as_str() {
            "closed" | "handed_off" => return Ok(format!("{} closed\n", s.label())),
            "closing" => return Ok(format!("{} closing\n", s.label())),
            _ => {}
        }
        self.store
            .set_backend_session_status(s.id, "closing")
            .map_err(internal)?;
        self.kick(s.id);
        Ok(format!("{} closing\n", s.label()))
    }

    // ---- 驱动 ----

    async fn drive(self: Arc<Self>, sid: i64) {
        let mut bound: Option<Bound> = None;
        loop {
            while let Step::Again = self.step(sid, &mut bound).await {}
            let mut tasks = lock(&self.tasks);
            if let Some(driver) = tasks.get_mut(&sid)
                && std::mem::take(&mut driver.kicked)
            {
                continue;
            }
            tasks.remove(&sid);
            return;
        }
    }

    /// 驱动的一步：检查会话、绑定、派发或等终态。
    async fn step(&self, sid: i64, bound: &mut Option<Bound>) -> Step {
        // 服务正在退出：静默结束，会话状态不变，重启后按启动时的规则再起驱动。
        if self.hub.closing() {
            return Step::Done;
        }
        let Ok(s) = self.store.backend_session(sid) else {
            return Step::Done;
        };
        if matches!(s.status.as_str(), "closed" | "handed_off") {
            // 交接时随旧账号关闭：中断进行中的回合，未结算的请求结算为 `interrupted`。
            for r in self.store.open_backend_requests(sid).unwrap_or_default() {
                if let (Some(b), Some(turn)) = (bound.as_ref(), &r.turn_id) {
                    let _ = self.store.mark_interrupt_sent(r.id);
                    let _ = b
                        .conn
                        .request(
                            "turn/interrupt",
                            json!({"threadId": b.thread, "turnId": turn}),
                        )
                        .await;
                }
                let _ = self.store.settle(&super::store_backend::Settle {
                    request_id: r.id,
                    phase: "interrupted".into(),
                    diagnostic: Some("会话已关闭".into()),
                    peer_limit: self.peer_limit,
                    ..Default::default()
                });
            }
            return Step::Done;
        }
        if s.status == "blocked" {
            return Step::Done;
        }
        let Ok(inst) = self.store.get_instance(&s.instance_id) else {
            return Step::Done;
        };
        // 主循环换代时可能先把会话标为 `detached`，进行中的回合同样要中断。
        if s.status == "detached" || inst.epoch != s.epoch || !inst.is_up() {
            // 换代或停机：中断进行中的回合，会话脱离，等 `resume`。
            if let Some(b) = bound.as_ref()
                && let Ok(Some(r)) = self.active(&s).map_err(|_| ())
                && let Some(turn) = r.turn_id
            {
                let _ = self.store.mark_interrupt_sent(r.id);
                let _ = b
                    .conn
                    .request(
                        "turn/interrupt",
                        json!({"threadId": b.thread, "turnId": turn}),
                    )
                    .await;
            }
            let _ = self.store.set_backend_session_status(sid, "detached");
            return Step::Done;
        }
        let open = self.store.open_backend_requests(sid).unwrap_or_default();
        if open.is_empty() {
            if s.status == "closing" {
                if let Some(b) = bound.as_ref() {
                    let _ = b
                        .conn
                        .request("thread/archive", json!({"threadId": b.thread}))
                        .await;
                } else if let (Some(account), Some(thread)) = (&s.account, &s.thread_id)
                    && let Ok(conn) = self.hub.conn(account)
                {
                    let _ = conn
                        .request("thread/archive", json!({"threadId": thread}))
                        .await;
                }
                let _ = self.store.set_backend_session_status(sid, "closed");
            }
            return Step::Done;
        }
        if bound
            .as_ref()
            .is_none_or(|b| b.conn.rpc.is_closed() || b.epoch != s.epoch)
        {
            match self.bind(&s, &inst).await {
                Ok(b) => {
                    *bound = Some(b);
                    self.reconcile(&s, bound.as_mut().expect("bound")).await;
                    return Step::Again;
                }
                Err(e) => {
                    if self.hub.closing() {
                        return Step::Done;
                    }
                    // 服务刚启动，账号进程还没就绪：`bind` 已等过一会儿，接着等。
                    // 进程起不来或退出时账号状态会改为 `error`，那时才阻塞。
                    if let Some(a) = &s.account
                        && self.hub.starting(a)
                        && self
                            .store
                            .codex_account(a)
                            .is_ok_and(|a| a.status == "ready")
                    {
                        return Step::Again;
                    }
                    tracing::warn!(session = sid, "子会话绑定失败：{e}");
                    let _ = self.store.set_backend_session_status(sid, "blocked");
                    return Step::Done;
                }
            }
        }
        let b = bound.as_mut().expect("bound");
        let req = match open.iter().find(|r| r.phase != "pending") {
            Some(r) => r.clone(),
            None => {
                let r = open[0].clone();
                if s.status == "closing" {
                    // 关闭后不再派发排队的输入。
                    let _ = self.store.settle(&super::store_backend::Settle {
                        request_id: r.id,
                        phase: "interrupted".into(),
                        diagnostic: Some("会话已关闭".into()),
                        peer_limit: self.peer_limit,
                        ..Default::default()
                    });
                    return Step::Again;
                }
                // Busy 只允许对账和接收旧回合的终态。下一次派发前，重新选回
                // 本代的环境并核对，否则 turn/start 会被并入另一个回合。
                if !b.verified {
                    *bound = None;
                    tokio::time::sleep(TICK).await;
                    return Step::Again;
                }
                match self.dispatch(&s, b, &r).await {
                    Some(r) => r,
                    None => return Step::Again,
                }
            }
        };
        self.wait_turn(&s, b, req).await
    }

    async fn bind(
        &self,
        s: &BackendSession,
        inst: &crate::store::Instance,
    ) -> Result<Bound, String> {
        let account = s.account.clone().ok_or("会话没有账号")?;
        let _ = self.hub.wait_conn(&account, CONN_WAIT).await;
        let (envb, conn) = self.hub.env(&s.instance_id, s.epoch, &account).await?;
        let notes = conn.rpc.subscribe();
        let instr = instructions::developer_instructions(inst, "sub");
        let env = Env {
            id: envb.env.id.clone(),
            cwd: s.cwd.clone(),
        };
        let sha = instructions::digest(&instr);
        let renew = s.thread_id.is_some() && s.instructions_sha.as_deref() != Some(sha.as_str());
        let (thread, bound) =
            match binding::bind_thread(&conn, &env, s.thread_id.as_deref(), &instr, renew).await {
                Ok(sel) => (sel.thread().to_string(), true),
                Err(BindError::Busy) => (s.thread_id.clone().unwrap_or_default(), false),
                Err(BindError::Failed(e)) => return Err(e),
            };
        let identity = self.hub.identity(&account);
        self.store
            .bind_backend_session(
                s.id,
                &thread,
                s.epoch,
                identity.as_ref(),
                bound.then_some(sha.as_str()),
            )
            .map_err(|e| e.to_string())?;
        Ok(Bound {
            conn,
            epoch: s.epoch,
            env,
            thread,
            verified: bound,
            notes,
        })
    }

    /// 绑定后的对账：与主会话相同（见实现文档“对账”）。
    async fn reconcile(&self, s: &BackendSession, b: &mut Bound) {
        let open = self.store.open_backend_requests(s.id).unwrap_or_default();
        let unsent = open.iter().all(|r| r.phase == "pending");
        if unsent {
            return;
        }
        let thread = binding::read_thread(&b.conn, &b.thread, true).await;
        let turns = thread.as_ref().map(proto::turns).unwrap_or_default();
        for req in open.into_iter().filter(|r| r.phase != "pending") {
            match turns.iter().find(|t| t.has_client_message(&req.client_id)) {
                Some(t) if t.terminal() => {
                    let mut m = Messages::default();
                    m.add_all(&t.items);
                    self.settle(&b.conn, &req, t, &m, false);
                }
                Some(t) if req.epoch == s.epoch => {
                    let _ = self
                        .store
                        .mark_backend_request(req.id, "running", Some(&t.id));
                }
                Some(t) => {
                    let _ = self.store.mark_interrupt_sent(req.id);
                    let _ = b
                        .conn
                        .request(
                            "turn/interrupt",
                            json!({"threadId": b.thread, "turnId": t.id}),
                        )
                        .await;
                    self.unknown(&req, "实例已换代，回合被中断");
                }
                None => self.unknown(&req, "找不到对应的回合"),
            }
        }
    }

    async fn dispatch(
        &self,
        s: &BackendSession,
        b: &Bound,
        req: &BackendRequest,
    ) -> Option<BackendRequest> {
        let input = req.input.clone().unwrap_or_default();
        if let Err(e) = self.store.mark_dispatched(req.id, &b.conn.tag()) {
            tracing::warn!(session = s.id, "子会话派发记录失败：{e}");
            tokio::time::sleep(TICK).await;
            return None;
        }
        let params = proto::turn_start(&b.thread, &req.client_id, &input, &b.env.id, &b.env.cwd);
        let _ = self.store.append_backend_event(
            s.id,
            Some(req.id),
            "input",
            None,
            None,
            &json!({"text": input}),
        );
        match b.conn.rpc.request("turn/start", params, RPC_WAIT).await {
            Ok(v) => {
                let turn = v["turn"]["id"].as_str();
                let _ = self.store.mark_backend_request(req.id, "running", turn);
            }
            Err(RpcError::Remote { message, .. }) => {
                let _ = self.store.settle(&super::store_backend::Settle {
                    request_id: req.id,
                    phase: "failed".into(),
                    diagnostic: Some(format!("turn/start 被拒绝：{message}")),
                    peer_limit: self.peer_limit,
                    ..Default::default()
                });
                return None;
            }
            Err(_) => {
                let _ = self.store.mark_backend_request(req.id, "submitted", None);
            }
        }
        self.store.backend_request(req.id).ok()
    }

    /// 等回合终态并结算。连接断开时丢掉绑定，下一步重新绑定并对账。
    async fn wait_turn(&self, s: &BackendSession, b: &mut Bound, req: BackendRequest) -> Step {
        let mut msgs = Messages::default();
        let mut disconnected = false;
        // 执行环境断开后已结算为 `unknown` 并中断回合。
        let mut cut = false;
        let mut turn = req.turn_id.clone();
        loop {
            let n = tokio::select! {
                n = b.notes.recv() => n,
                _ = b.conn.rpc.closed() => return Step::Again,
                _ = tokio::time::sleep(TICK) => {
                    // 会话被关闭、脱离或换代时交给下一步处理。
                    let cur = self.store.backend_session(s.id).ok();
                    let epoch = self.store.get_instance(&s.instance_id).map(|i| i.epoch).ok();
                    if cur.is_none_or(|c| {
                        matches!(c.status.as_str(), "closed" | "handed_off" | "detached" | "blocked")
                    }) || epoch != Some(s.epoch)
                    {
                        return Step::Again;
                    }
                    if turn.is_none() {
                        // 回执丢失：按客户端消息 ID 找回合。
                        self.reconcile(s, b).await;
                        return Step::Again;
                    }
                    continue;
                }
            };
            let n: Notification = match n {
                Ok(n) => n,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.reconcile(s, b).await;
                    return Step::Again;
                }
                Err(broadcast::error::RecvError::Closed) => return Step::Again,
            };
            let p = &n.params;
            if p["threadId"].as_str() != Some(b.thread.as_str()) {
                continue;
            }
            match n.method.as_str() {
                "turn/started" => {
                    let id = p["turn"]["id"].as_str().map(str::to_string);
                    if turn.is_none() {
                        turn = id.clone();
                    }
                    if turn == id {
                        let _ = self.store.append_backend_event(
                            s.id,
                            Some(req.id),
                            "started",
                            id.as_deref(),
                            None,
                            &json!({}),
                        );
                    }
                    if disconnected && !cut {
                        cut = self.cut(b, &req, turn.as_deref()).await;
                    }
                }
                "item/completed" => {
                    let item = &p["item"];
                    if item["type"] == "userMessage" {
                        continue;
                    }
                    let mine = turn.as_deref() == p["turnId"].as_str();
                    if mine {
                        msgs.add(item);
                    }
                    let (kind, content) = proto::item_event(item);
                    let _ = self.store.append_backend_event(
                        s.id,
                        mine.then_some(req.id),
                        kind,
                        p["turnId"].as_str(),
                        item["id"].as_str(),
                        &content,
                    );
                }
                "error" => {
                    // Codex 的重试与错误通知：只记事件，不改请求。
                    if turn.is_some() && turn.as_deref() == p["turnId"].as_str() {
                        let (kind, content) = proto::error_event(p);
                        let _ = self.store.append_backend_event(
                            s.id,
                            Some(req.id),
                            kind,
                            turn.as_deref(),
                            None,
                            &content,
                        );
                    }
                }
                "thread/environment/disconnected" => {
                    if p["environmentId"].as_str() == Some(b.env.id.as_str()) {
                        disconnected = true;
                        if !cut {
                            cut = self.cut(b, &req, turn.as_deref()).await;
                        }
                    }
                }
                "turn/completed" => {
                    let Some(t) = TurnInfo::parse(&p["turn"]) else {
                        continue;
                    };
                    if turn.as_deref() != Some(t.id.as_str())
                        && !t.has_client_message(&req.client_id)
                    {
                        continue;
                    }
                    msgs.add_all(&t.items);
                    if let Ok(th) = binding::read_thread(&b.conn, &b.thread, true).await
                        && let Some(full) = proto::turns(&th).into_iter().find(|x| x.id == t.id)
                    {
                        msgs.add_all(&full.items);
                    }
                    self.settle(&b.conn, &req, &t, &msgs, disconnected);
                    if t.status == "interrupted" {
                        let _ = b
                            .conn
                            .request(
                                "thread/backgroundTerminals/clean",
                                json!({"threadId": b.thread}),
                            )
                            .await;
                    }
                    return Step::Again;
                }
                _ => {}
            }
        }
    }

    /// 执行环境断开：结算为 `unknown`（只通知父会话一次），回合 ID 已知时中断回合。
    /// 返回是否已中断（回合 ID 未知时等 `turn/started` 再来）。
    async fn cut(&self, b: &Bound, req: &BackendRequest, turn: Option<&str>) -> bool {
        let _ = self.store.settle(&super::store_backend::Settle {
            request_id: req.id,
            phase: "unknown".into(),
            turn_id: turn.map(str::to_string),
            disconnected: true,
            peer_limit: self.peer_limit,
            ..Default::default()
        });
        let Some(turn) = turn else { return false };
        let _ = self.store.mark_interrupt_sent(req.id);
        let _ = b
            .conn
            .request(
                "turn/interrupt",
                json!({"threadId": b.thread, "turnId": turn}),
            )
            .await;
        true
    }

    fn settle(
        &self,
        conn: &Conn,
        req: &BackendRequest,
        t: &TurnInfo,
        msgs: &Messages,
        disconnected: bool,
    ) {
        // 请求上的“发过中断”可能是 `interrupt` 命令记的：按库里的值判断。
        let fresh = self.store.backend_request(req.id).ok();
        let restart = super::store_backend::interrupted_by_restart(
            fresh.as_ref().unwrap_or(req),
            &t.status,
            &conn.tag(),
        );
        let (phase, diagnostic) = if restart {
            (
                "unknown".to_string(),
                Some(super::store_backend::CONN_CHANGED.to_string()),
            )
        } else {
            (t.phase().to_string(), t.error.clone())
        };
        let r = self.store.settle(&super::store_backend::Settle {
            request_id: req.id,
            phase,
            turn_id: Some(t.id.clone()),
            final_answers: msgs.final_answers(),
            diagnostic,
            disconnected,
            peer_limit: self.peer_limit,
        });
        if let Err(e) = r {
            tracing::warn!("子会话结算失败：{e}");
        }
    }

    fn unknown(&self, req: &BackendRequest, why: &str) {
        let _ = self.store.settle(&super::store_backend::Settle {
            request_id: req.id,
            phase: "unknown".into(),
            diagnostic: Some(why.into()),
            peer_limit: self.peer_limit,
            ..Default::default()
        });
    }
}

struct Bound {
    conn: Arc<Conn>,
    /// 绑定时会话的代次；`resume` 换代后旧绑定作废，重新绑定并对账。
    epoch: i64,
    env: Env,
    thread: String,
    verified: bool,
    notes: broadcast::Receiver<Notification>,
}

enum Step {
    Again,
    Done,
}

fn internal(e: StoreError) -> (i32, String) {
    (1, e.to_string())
}

fn text(stdin: &[u8]) -> Result<String, (i32, String)> {
    let s = String::from_utf8_lossy(stdin).into_owned();
    if s.trim().is_empty() {
        return Err((2, "正文为空（从 stdin 读取）".into()));
    }
    Ok(s)
}

/// 事件的一行显示。
fn event_line(e: &super::store_backend::BackendEvent) -> String {
    let c = &e.content;
    let first = |v: &Value| -> String {
        v.as_str()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    };
    let req = e.request_id.map(|r| format!(" r{r}")).unwrap_or_default();
    match e.kind.as_str() {
        "output" => format!(
            "output{req} {}: {}",
            c["phase"].as_str().unwrap_or("-"),
            c["text"].as_str().unwrap_or("")
        ),
        "progress" => {
            let mut s = format!("progress{req} {}", c["type"].as_str().unwrap_or(""));
            if let Some(cmd) = c["command"].as_str() {
                s.push_str(&format!(" `{cmd}`"));
            }
            if let Some(code) = c["exit_code"].as_i64() {
                s.push_str(&format!(" exit {code}"));
            }
            if let Some(o) = c["output"].as_str()
                && !o.is_empty()
            {
                s.push_str(&format!("\n{o}"));
            }
            s
        }
        "input" => format!("input{req}: {}", first(&c["text"])),
        "started" => format!("started{req}"),
        other => {
            let mut s = format!("{other}{req}");
            if let Some(a) = c["final_answer"].as_str() {
                s.push_str(&format!(": {}", first(&json!(a))));
            } else if let Some(d) = c["diagnostic"].as_str() {
                s.push_str(&format!(": {d}"));
            }
            s
        }
    }
}

#[cfg(test)]
mod tests;

/// 原因只取第一行，供 `status` 输出。
fn one_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}
