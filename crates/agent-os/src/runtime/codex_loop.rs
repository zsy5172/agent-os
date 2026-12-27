//! L3 主后端循环（13）：实例主后端为 `codex` 时代替原生模型循环。
//!
//! 每个实例代次一个任务：确保主会话与线程绑定，按批派发来信，回合进行中按条件追加，
//! 收到终态后结算（自动回复与抑制在 [`Store::settle`]），连接或代次变化后对账。

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::broadcast;

use crate::backend::codex::account::Conn;
use crate::backend::codex::binding::{self, BindError, Env};
use crate::backend::codex::proto::{self, Messages, TurnInfo};
use crate::backend::codex::{Hub, WORKSPACE, instructions};
use crate::backend::jsonrpc::{Notification, RpcError};
use crate::store::{Notice, Store, StoreError};

use super::agent_loop::is_loop_state;
use super::store_backend::{
    BackendRequest, CONN_CHANGED, NewSession, QueueSteer, QueueTurn, Settle, TurnBatch,
    interrupted_by_restart, steerable,
};

/// 派发回执的等待时间（自定）。
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(60);
/// 没有事件时重新检查的间隔。
const TICK: Duration = Duration::from_secs(5);
/// 绑定前等账号进程就绪的时间（自定）。
const CONN_WAIT: Duration = Duration::from_secs(2);
/// 停机时等待被中断回合终态的时间（自定）。
const STOP_WAIT: Duration = Duration::from_secs(5);

pub struct CodexLoop {
    pub id: String,
    pub epoch: i64,
    pub store: Arc<Store>,
    pub hub: Arc<Hub>,
    /// 实例间消息每小时上限（`[messages] peer_per_hour`）。
    pub peer_limit: i64,
}

/// 进行中的回合。
struct Active {
    req: BackendRequest,
    turn: Option<String>,
    msgs: Messages,
    disconnected: bool,
    /// 执行环境断开后已结算为 `unknown` 并中断回合。
    cut: bool,
    /// 自动回复目标的来源与发送方（追加的条件）。
    target: Option<(String, String)>,
    /// 已尝试追加的最后一条记录。
    steered_upto: i64,
}

/// 绑定好的主线程。
struct Bound {
    conn: Arc<Conn>,
    env: Env,
    session: i64,
    thread: String,
    notes: broadcast::Receiver<Notification>,
    /// 线程已选回本代环境并核对过。线程还有进行中的回合时先不核对（`BindError::Busy`），
    /// 等回合结束后重新绑定。
    verified: bool,
}

/// Codex 核对失败造成的暂停，原因以此开头。
const PAUSE_PREFIX: &str = "Codex 核对失败：";

/// 本轮不能继续的原因。
enum Hold {
    /// 实例已停止、换代或改回原生后端。
    Stop,
    /// 暂时不能派发，说明原因，稍后再试。
    Wait(String),
    /// 注册执行环境或核对线程失败：实例暂停，稍后再试（runtime.md 暂停）。
    Pause(String),
}

impl From<StoreError> for Hold {
    fn from(e: StoreError) -> Self {
        Hold::Wait(format!("数据库错误：{e}"))
    }
}

/// 渲染一批记录：第一行是自动回复目标，空一行，然后按 02 逐条渲染。
pub fn render_input(batch: &TurnBatch) -> String {
    let head = match &batch.target {
        Some((seq, _)) => format!("自动回复目标：m{seq}"),
        None => "自动回复目标：none".to_string(),
    };
    let body: Vec<String> = batch.rows.iter().map(crate::render::render).collect();
    format!("{head}\n\n{}", body.join(""))
}

/// 目标来信的来源与发送方。
fn target_of(batch: &TurnBatch) -> Option<(String, String)> {
    let (seq, _) = batch.target.as_ref()?;
    let row = batch
        .rows
        .iter()
        .find(|r| r.payload["event_seq"].as_i64() == Some(*seq))?;
    Some((
        row.payload["source"].as_str()?.to_string(),
        row.payload["from"].as_str()?.to_string(),
    ))
}

impl CodexLoop {
    fn current(&self) -> bool {
        self.store.loop_state(&self.id).is_ok_and(|s| {
            s.epoch == self.epoch && s.enabled && (is_loop_state(&s.state) || s.state == "paused")
        }) && self
            .store
            .get_instance(&self.id)
            .is_ok_and(|i| i.backend == "codex")
    }

    pub async fn run(self) {
        tracing::info!(instance = %self.id, epoch = self.epoch, "Codex 主后端循环开始");
        let mut rx = self.store.subscribe();
        let mut bound: Option<Bound> = None;
        let mut active: Option<Active> = None;
        let mut noted: Option<String> = None;
        // 实例因 Codex 核对失败而暂停（runtime.md 暂停），可能是服务重启前的上一个循环标的。
        let mut paused_here = self.store.get_instance(&self.id).is_ok_and(|i| {
            i.state == "paused"
                && i.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with(PAUSE_PREFIX))
        });
        loop {
            // 服务退出时静默结束：进行中的回合留给重启后的对账。
            if !self.current() || self.hub.closing() {
                break;
            }
            if active.is_none() && !self.hub.connected(&self.id) {
                self.next_notice(&mut rx, TICK).await;
                continue;
            }
            match self.prepare(&mut bound, &mut active).await {
                Ok(()) => {
                    noted = None;
                    // 绑定成功说明执行环境已注册，握手也已完成，任何暂停都可以解除。
                    paused_here = false;
                    let _ = self.store.resume_paused(&self.id, Some(self.epoch));
                }
                Err(Hold::Stop) => break,
                // 服务正在退出，账号进程是被服务自己关掉的；或者实例正在停止，实例里的命令因此
                // 失败：不暂停、不记录、不唤醒。
                Err(_) if self.hub.closing() || !self.current() => break,
                Err(hold @ (Hold::Wait(_) | Hold::Pause(_))) => {
                    let (why, pause) = match hold {
                        Hold::Pause(w) => (w, true),
                        Hold::Wait(w) => (w, false),
                        Hold::Stop => unreachable!(),
                    };
                    if pause {
                        paused_here |= self
                            .store
                            .pause_loop(&self.id, self.epoch, &why)
                            .unwrap_or(false);
                    } else if std::mem::take(&mut paused_here) {
                        // 本循环造成的暂停已不是现在的原因，改回等待。
                        let _ = self.store.resume_paused(&self.id, Some(self.epoch));
                    }
                    if noted.as_deref() != Some(why.as_str()) {
                        let what = if pause { "暂停" } else { "等待" };
                        tracing::warn!(instance = %self.id, "Codex 主后端{what}：{why}");
                        let _ = self.store.record_system(
                            &self.id,
                            json!({"kind": "backend", "text": format!("Codex 主后端{what}：{why}")}),
                            false,
                            false,
                        );
                        noted = Some(why);
                    }
                    bound = None;
                    let _ = self.store.set_loop_state(&self.id, self.epoch, "waiting");
                    // 等本实例的通知、账号进程重启，或定时重试。
                    let watch = self
                        .store
                        .get_instance(&self.id)
                        .ok()
                        .and_then(|i| i.codex_account)
                        .and_then(|a| self.hub.watch_conn(&a));
                    tokio::select! {
                        _ = self.next_notice(&mut rx, TICK) => {}
                        _ = async {
                            match watch {
                                Some(mut w) => { let _ = w.changed().await; }
                                None => std::future::pending().await,
                            }
                        } => {}
                    }
                    continue;
                }
            }
            let Some(b) = bound.as_mut() else { continue };
            if active.is_none() {
                match self.dispatch(b).await {
                    Ok(Some(a)) => {
                        active = Some(a);
                        continue;
                    }
                    Ok(None) => {}
                    Err(why) => {
                        tracing::warn!(instance = %self.id, "派发失败：{why}");
                        bound = None;
                        continue;
                    }
                }
            }
            let state = if active.is_some() {
                "thinking"
            } else {
                "waiting"
            };
            let _ = self.store.set_loop_state(&self.id, self.epoch, state);
            self.wait(b, &mut active, &mut rx).await;
            if b.conn.rpc.is_closed() {
                bound = None;
            }
        }
        // 停止、换代或改回原生：中断进行中的回合，稍等它的终态；等不到时留给下一代对账。
        // 服务退出时不中断，回合留给重启后的对账。
        if !self.hub.closing()
            && let (Some(b), Some(a)) = (bound.as_mut(), active.take())
        {
            self.stop_turn(b, a).await;
        }
        // 执行环境由同代主、子会话共享，不因主后端交接而撤销。真正终止的
        // 代次才撤销中继并脱离该代子会话，后续代次的绑定不受影响。
        self.hub.retire_epoch(&self.id, self.epoch).await;
        tracing::info!(instance = %self.id, epoch = self.epoch, "Codex 主后端循环结束");
    }

    /// 中断回合并在几秒内等它的终态结算。
    async fn stop_turn(&self, b: &mut Bound, a: Active) {
        let Some(turn) = a.turn.clone() else { return };
        let _ = self.store.mark_interrupt_sent(a.req.id);
        let _ = b
            .conn
            .request(
                "turn/interrupt",
                json!({"threadId": b.thread, "turnId": turn}),
            )
            .await;
        let mut slot = Some(a);
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        while slot.is_some() {
            match tokio::time::timeout_at(deadline, b.notes.recv()).await {
                Ok(Ok(n)) => self.on_note(b, &mut slot, n).await,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
    }

    /// 等到本实例的一条通知（取消安全）。
    async fn own_notice(&self, rx: &mut broadcast::Receiver<Notice>) -> Option<Notice> {
        loop {
            match rx.recv().await {
                Ok(n) => {
                    let inst = match &n {
                        Notice::Item { instance, .. }
                        | Notice::Update { instance, .. }
                        | Notice::State { instance } => instance,
                    };
                    if inst == &self.id {
                        return Some(n);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => return None,
                Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
            }
        }
    }

    async fn next_notice(&self, rx: &mut broadcast::Receiver<Notice>, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => return,
                Ok(Ok(n)) => {
                    let inst = match &n {
                        Notice::Item { instance, .. }
                        | Notice::Update { instance, .. }
                        | Notice::State { instance } => instance,
                    };
                    if inst == &self.id {
                        return;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => return,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    tokio::time::sleep_until(deadline).await;
                    return;
                }
            }
        }
    }

    /// 确保账号就绪、主会话存在、线程已绑定且对账完成。需要时交接。
    async fn prepare(
        &self,
        bound: &mut Option<Bound>,
        active: &mut Option<Active>,
    ) -> Result<(), Hold> {
        let inst = self.store.get_instance(&self.id)?;
        if inst.backend != "codex" {
            return Err(Hold::Stop);
        }
        let account = inst
            .codex_account
            .clone()
            .ok_or_else(|| Hold::Wait("实例没有设置 Codex 账号".into()))?;
        let acct = self
            .store
            .codex_account(&account)
            .map_err(|_| Hold::Wait(format!("Codex 账号 {account} 不存在")))?;
        let instr = instructions::developer_instructions(&inst, "main");
        let sha = instructions::digest(&instr);
        let mut current = self.store.main_backend_session(&self.id)?;
        let mut summary = None;
        if let Some(s) = &current
            && active.is_none()
        {
            let reason = if s.account.as_deref() != Some(account.as_str()) {
                Some("account_changed")
            } else if let (Some(a), Some(b)) = (&s.account_identity, &acct.identity)
                && !proto::same_identity(a, b)
            {
                Some("identity_changed")
            } else {
                None
            };
            if let Some(r) = reason {
                match self.store.handoff_main(&self.id, "codex", r, None) {
                    Ok(text) => {
                        tracing::info!(instance = %self.id, "主会话交接：{r}");
                        summary = Some(text);
                        current = None;
                        *bound = None;
                    }
                    // 还有未结算的请求：先结算，下一轮再交接。
                    Err(StoreError::Conflict(_)) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let session = match current {
            Some(s) => s,
            None => {
                if acct.status != "ready" {
                    return Err(Hold::Wait(format!(
                        "Codex 账号 {account} 未就绪（{}）",
                        acct.status
                    )));
                }
                let summary =
                    summary.or_else(|| self.store.last_handoff_summary(&self.id).ok().flatten());
                self.store.create_backend_session(&NewSession {
                    instance: &self.id,
                    role: "main",
                    parent: None,
                    backend: "codex",
                    version: self.hub.version(),
                    account: Some(&account),
                    identity: acct.identity.as_ref(),
                    cwd: WORKSPACE,
                    epoch: self.epoch,
                    instructions_sha: Some(&sha),
                    handoff_summary: summary.as_deref(),
                })?
            }
        };
        if acct.status != "ready" {
            *bound = None;
            return Err(Hold::Wait(format!(
                "Codex 账号 {account} 未就绪（{}）",
                acct.status
            )));
        }
        // 开发者说明改过（授予硬件或管理权、改补充要求、升级）：没有进行中的回合时重新绑定，
        // 线程不换，换上新说明。
        let renew = active.is_none()
            && session.thread_id.is_some()
            && session
                .instructions_sha
                .as_deref()
                .is_some_and(|x| x != sha);
        if let Some(b) = bound.as_ref()
            && !renew
            && b.session == session.id
            && !b.conn.rpc.is_closed()
            && session.status != "blocked"
            && (b.verified || active.is_some())
        {
            return Ok(());
        }
        // 绑定：注册本代环境，新建或恢复线程，核对。账号进程正在启动时稍等，仍没有
        // 就绪（慢设备上要好几秒）就下一轮再来。
        let _ = self.hub.wait_conn(&account, CONN_WAIT).await;
        let starting = || Hold::Wait(format!("账号 {account} 的 app-server 未就绪"));
        if self.hub.starting(&account) {
            return Err(starting());
        }
        // 途中账号进程退出也只是等它重启；连着却失败才是核对失败。
        let failed = |e: String| {
            if self.hub.starting(&account) {
                return starting();
            }
            if !self.hub.closing() {
                let _ = self.store.set_backend_session_status(session.id, "blocked");
            }
            Hold::Pause(format!("{PAUSE_PREFIX}{e}"))
        };
        let (envb, conn) = self
            .hub
            .env(&self.id, self.epoch, &account)
            .await
            .map_err(failed)?;
        let notes = conn.rpc.subscribe();
        let (thread, verified) = match binding::bind_thread(
            &conn,
            &envb.env,
            session.thread_id.as_deref(),
            &instr,
            renew,
        )
        .await
        {
            Ok(sel) => (sel.thread().to_string(), true),
            // 线程还有进行中的回合（多半是本会话的请求）：先对账，等它结束后再选回环境、
            // 核对，核对前不派发新回合。只有已有线程会返回 `Busy`。
            Err(BindError::Busy) => match session.thread_id.clone() {
                Some(t) => (t, false),
                None => return Err(Hold::Wait("线程还有进行中的回合".into())),
            },
            Err(BindError::Failed(e)) => return Err(failed(e)),
        };
        self.store.bind_backend_session(
            session.id,
            &thread,
            self.epoch,
            acct.identity.as_ref(),
            if session.thread_id.is_none() || (renew && verified) {
                Some(&sha)
            } else {
                None
            },
        )?;
        if matches!(session.status.as_str(), "blocked" | "detached") {
            self.store.set_backend_session_status(session.id, "idle")?;
        }
        let mut b = Bound {
            conn,
            env: envb.env.clone(),
            session: session.id,
            thread,
            notes,
            verified,
        };
        *active = self.reconcile(&mut b).await;
        if !b.verified && active.is_none() {
            // 进行中的回合不是本会话在等的：等它结束，先不派发。
            return Err(Hold::Wait(format!("线程 {} 还有进行中的回合", b.thread)));
        }
        *bound = Some(b);
        Ok(())
    }

    /// 对账（见实现文档“对账”）。返回仍在进行的本代回合。
    async fn reconcile(&self, b: &mut Bound) -> Option<Active> {
        match self.try_reconcile(b).await {
            Ok(active) => active,
            Err(e) => {
                // 读不到请求或没能合并追加时，不能当作队列已空去派发下一批。
                tracing::warn!(session = b.session, "回合对账失败：{e}");
                b.verified = false;
                None
            }
        }
    }

    async fn try_reconcile(&self, b: &mut Bound) -> Result<Option<Active>, StoreError> {
        let open = self.store.open_backend_requests(b.session)?;
        let steers = self.store.pending_steers(b.session)?;
        if open.is_empty() && steers.is_empty() {
            return Ok(None);
        }
        let thread = binding::read_thread(&b.conn, &b.thread, true).await;
        let turns = thread.as_ref().map(proto::turns).unwrap_or_default();
        // 追加的回执落库前 Main 可能已经退出。只有同一回合同时包含原来信
        // 和追加的客户端消息 ID 才能并入，否则来信仍然排队。
        for steer in steers {
            let found = turns
                .iter()
                .find(|t| t.has_client_message(&steer.client_id));
            if let Some(turn) = found
                && let Some(orig) = open.iter().find(|r| turn.has_client_message(&r.client_id))
            {
                self.store.merge_steer(steer.id, orig.id, &turn.id)?;
            } else {
                self.store
                    .fail_steer(steer.id, "对账时没有查到追加所属的回合")?;
            }
        }
        let mut keep = None;
        for req in open {
            let found = turns.iter().find(|t| t.has_client_message(&req.client_id));
            match (found, &thread) {
                (Some(t), _) if t.terminal() => {
                    let mut msgs = Messages::default();
                    msgs.add_all(&t.items);
                    self.settle(&b.conn, &req, t, &msgs, false);
                }
                (Some(t), _) if req.epoch == self.epoch && keep.is_none() => {
                    let mut msgs = Messages::default();
                    msgs.add_all(&t.items);
                    let _ = self
                        .store
                        .mark_backend_request(req.id, "running", Some(&t.id));
                    // 对账后恢复追加的条件：自动回复目标的来源与发送方。
                    let target = self.store.reply_target(&req).ok().flatten();
                    keep = Some(Active {
                        target,
                        steered_upto: 0,
                        req,
                        turn: Some(t.id.clone()),
                        msgs,
                        disconnected: false,
                        cut: false,
                    });
                }
                (Some(t), _) => {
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
                (None, Ok(_))
                    if req.phase == "pending"
                        && req.conn_tag.is_none()
                        && req.epoch == self.epoch
                        && req.decision == self.store.loop_state(&self.id)?.decision =>
                {
                    // 线程忙时还没核对执行环境，不能把排队的输入追加到别的回合。
                    if !b.verified || keep.is_some() {
                        continue;
                    }
                    let target = self.store.reply_target(&req).ok().flatten();
                    if let Some(a) = self.start_turn(b, req, target).await {
                        keep = Some(a);
                    }
                }
                (None, _) => self.unknown(&req, "找不到对应的回合"),
            }
        }
        Ok(keep)
    }

    fn unknown(&self, req: &BackendRequest, why: &str) {
        let _ = self.store.settle(&Settle {
            request_id: req.id,
            phase: "unknown".into(),
            diagnostic: Some(why.into()),
            peer_limit: self.peer_limit,
            ..Default::default()
        });
    }

    fn settle(
        &self,
        conn: &Conn,
        req: &BackendRequest,
        turn: &TurnInfo,
        msgs: &Messages,
        disconnected: bool,
    ) {
        // 请求上的“发过中断”可能是别处（管理端）记的：按库里的值判断。
        let fresh = self.store.backend_request(req.id).ok();
        let restart =
            interrupted_by_restart(fresh.as_ref().unwrap_or(req), &turn.status, &conn.tag());
        let (phase, diagnostic) = if restart {
            ("unknown".to_string(), Some(CONN_CHANGED.to_string()))
        } else {
            (turn.phase().to_string(), turn.error.clone())
        };
        let r = self.store.settle(&Settle {
            request_id: req.id,
            phase,
            turn_id: Some(turn.id.clone()),
            final_answers: msgs.final_answers(),
            diagnostic,
            disconnected,
            peer_limit: self.peer_limit,
        });
        if let Err(e) = r {
            tracing::warn!(instance = %self.id, "结算失败：{e}");
        }
    }

    /// 取下一批并派发。没有可派发的内容时返回 `Ok(None)`。
    async fn dispatch(&self, b: &mut Bound) -> Result<Option<Active>, String> {
        let st = self.store.loop_state(&self.id).map_err(|e| e.to_string())?;
        let Some(batch) = self
            .store
            .next_turn_batch(&self.id, st.delivered_seq)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let input = render_input(&batch);
        let Some(req) = self
            .store
            .queue_turn(&QueueTurn {
                instance: &self.id,
                session: b.session,
                epoch: self.epoch,
                decision: st.decision,
                batch: &batch,
                input: &input,
            })
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        Ok(self.start_turn(b, req, target_of(&batch)).await)
    }

    /// `turn/start`。回执错误时结算为 `failed`；回执丢失时记 `submitted`，交给对账。
    async fn start_turn(
        &self,
        b: &mut Bound,
        req: BackendRequest,
        target: Option<(String, String)>,
    ) -> Option<Active> {
        let input = req.input.clone().unwrap_or_default();
        let params = proto::turn_start(&b.thread, &req.client_id, &input, &b.env.id, &b.env.cwd);
        if let Err(e) = self.store.mark_dispatched(req.id, &b.conn.tag()) {
            tracing::warn!(request = req.id, "派发记录失败：{e}");
            // 标记没落库，不发到外部，先重新绑定并核对这个 pending 请求。
            b.verified = false;
            return None;
        }
        match b
            .conn
            .rpc
            .request("turn/start", params, DISPATCH_TIMEOUT)
            .await
        {
            Ok(v) => {
                let turn = v["turn"]["id"].as_str().map(str::to_string);
                let _ = self
                    .store
                    .mark_backend_request(req.id, "running", turn.as_deref());
                Some(Active {
                    steered_upto: req.upto.unwrap_or(0),
                    req,
                    turn,
                    msgs: Messages::default(),
                    disconnected: false,
                    cut: false,
                    target,
                })
            }
            Err(RpcError::Remote { message, .. }) => {
                let why = format!("turn/start 被拒绝：{message}");
                let _ = self.store.settle(&Settle {
                    request_id: req.id,
                    phase: "failed".into(),
                    diagnostic: Some(why.clone()),
                    peer_limit: self.peer_limit,
                    ..Default::default()
                });
                let _ = self.store.record_system(
                    &self.id,
                    json!({"kind": "backend", "text": format!("请求 r{} 失败：{why}", req.id)}),
                    false,
                    false,
                );
                None
            }
            Err(_) => {
                let _ = self.store.mark_backend_request(req.id, "submitted", None);
                // 回执丢失：保持进行中，等通知或对账。
                Some(Active {
                    steered_upto: req.upto.unwrap_or(0),
                    req,
                    turn: None,
                    msgs: Messages::default(),
                    disconnected: false,
                    cut: false,
                    target,
                })
            }
        }
    }

    /// 等待通知、新来信或定时检查，处理一件事后返回。
    async fn wait(
        &self,
        b: &mut Bound,
        active: &mut Option<Active>,
        rx: &mut broadcast::Receiver<Notice>,
    ) {
        tokio::select! {
            n = b.notes.recv() => match n {
                Ok(n) => self.on_note(b, active, n).await,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // 落后时按线程对账。
                    if active.is_some() {
                        *active = self.reconcile(b).await;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {}
            },
            n = self.own_notice(rx) => {
                if matches!(n, Some(Notice::Item { .. }) | None) {
                    self.try_steer(b, active).await;
                }
            }
            _ = b.conn.rpc.closed() => {}
            _ = tokio::time::sleep(TICK) => {
                // 回执丢失的请求：按客户端消息 ID 找回合。
                if active.as_ref().is_some_and(|a| a.turn.is_none()) {
                    *active = self.reconcile(b).await;
                }
            }
        }
    }

    async fn on_note(&self, b: &mut Bound, active: &mut Option<Active>, n: Notification) {
        let p = &n.params;
        if p["threadId"].as_str() != Some(b.thread.as_str()) {
            return;
        }
        match n.method.as_str() {
            "turn/started" => {
                if let Some(a) = active.as_mut() {
                    let id = p["turn"]["id"].as_str().map(str::to_string);
                    if a.turn.is_none() {
                        a.turn = id.clone();
                    }
                    if a.turn == id {
                        let _ = self.store.append_backend_event(
                            b.session,
                            Some(a.req.id),
                            "started",
                            id.as_deref(),
                            None,
                            &json!({}),
                        );
                    }
                    if a.disconnected {
                        self.cut(b, a).await;
                    }
                }
            }
            "item/completed" => {
                let item = &p["item"];
                if item["type"] == "userMessage" {
                    return;
                }
                let turn = p["turnId"].as_str();
                let req = active
                    .as_ref()
                    .filter(|a| a.turn.as_deref() == turn)
                    .map(|a| a.req.id);
                if let Some(a) = active.as_mut().filter(|a| a.turn.as_deref() == turn) {
                    a.msgs.add(item);
                }
                let (kind, content) = proto::item_event(item);
                let _ = self.store.append_backend_event(
                    b.session,
                    req,
                    kind,
                    turn,
                    item["id"].as_str(),
                    &content,
                );
            }
            "error" => {
                // Codex 的重试与错误通知：只记事件，不改请求（实现记录“重试与错误通知”）。
                let turn = p["turnId"].as_str();
                if let Some(a) = active.as_ref().filter(|a| a.turn.as_deref() == turn) {
                    let (kind, content) = proto::error_event(p);
                    let _ = self.store.append_backend_event(
                        b.session,
                        Some(a.req.id),
                        kind,
                        turn,
                        None,
                        &content,
                    );
                }
            }
            "thread/environment/disconnected" => {
                if p["environmentId"].as_str() == Some(b.env.id.as_str())
                    && let Some(a) = active.as_mut()
                {
                    a.disconnected = true;
                    self.cut(b, a).await;
                }
            }
            "turn/completed" => {
                let Some(turn) = TurnInfo::parse(&p["turn"]) else {
                    return;
                };
                let mine = active.as_ref().is_some_and(|a| {
                    a.turn.as_deref() == Some(turn.id.as_str())
                        || turn.has_client_message(&a.req.client_id)
                });
                if mine {
                    let a = active.take().expect("checked");
                    self.finish(b, a, turn).await;
                } else {
                    // 迟到的终态：找到对应的未结算请求就结算，否则只归档。
                    self.late(b, &turn);
                }
            }
            _ => {}
        }
    }

    /// 执行环境断开：结算为 `unknown`（写唤醒事件），回合 ID 已知时中断回合，免得模型在
    /// 同一回合重跑结果未知的命令（实现记录“执行环境断开”）。之后的终态只归档。
    async fn cut(&self, b: &Bound, a: &mut Active) {
        if a.cut {
            return;
        }
        let _ = self.store.settle(&Settle {
            request_id: a.req.id,
            phase: "unknown".into(),
            turn_id: a.turn.clone(),
            disconnected: true,
            peer_limit: self.peer_limit,
            ..Default::default()
        });
        let Some(turn) = a.turn.clone() else { return };
        a.cut = true;
        let _ = self.store.mark_interrupt_sent(a.req.id);
        let _ = b
            .conn
            .request(
                "turn/interrupt",
                json!({"threadId": b.thread, "turnId": turn}),
            )
            .await;
    }

    async fn finish(&self, b: &Bound, mut a: Active, turn: TurnInfo) {
        a.msgs.add_all(&turn.items);
        // 通知里的项可能不全：再读一次线程，按项 ID 合并。
        if let Ok(t) = binding::read_thread(&b.conn, &b.thread, true).await
            && let Some(full) = proto::turns(&t).into_iter().find(|x| x.id == turn.id)
        {
            a.msgs.add_all(&full.items);
        }
        self.settle(&b.conn, &a.req, &turn, &a.msgs, a.disconnected);
        if turn.status == "interrupted" {
            let _ = b
                .conn
                .request(
                    "thread/backgroundTerminals/clean",
                    json!({"threadId": b.thread}),
                )
                .await;
        }
    }

    fn late(&self, b: &Bound, turn: &TurnInfo) {
        let Ok(open) = self.store.open_backend_requests(b.session) else {
            return;
        };
        for req in open {
            if turn.has_client_message(&req.client_id) {
                let mut msgs = Messages::default();
                msgs.add_all(&turn.items);
                self.settle(&b.conn, &req, turn, &msgs, false);
                return;
            }
        }
        let _ = self.store.append_backend_event(
            b.session,
            None,
            turn.phase(),
            Some(&turn.id),
            None,
            &json!({"late": true}),
        );
    }

    /// 回合进行中到达新来信：满足条件时 `turn/steer`。
    async fn try_steer(&self, b: &mut Bound, active: &mut Option<Active>) {
        let Some(a) = active.as_mut() else { return };
        let (Some(turn), Some((source, from))) = (a.turn.clone(), a.target.clone()) else {
            return;
        };
        let Ok(st) = self.store.loop_state(&self.id) else {
            return;
        };
        let Ok(Some(batch)) = self.store.next_turn_batch(&self.id, st.delivered_seq) else {
            return;
        };
        let Some(row) = batch.rows.first() else {
            return;
        };
        if row.seq <= a.steered_upto {
            return;
        }
        a.steered_upto = row.seq;
        if !steerable(row, &source, &from) {
            return;
        }
        let Some(event_seq) = row.payload["event_seq"].as_i64() else {
            return;
        };
        let input = crate::render::render(row);
        let Ok(Some(req)) = self.store.record_steer(&QueueSteer {
            instance: &self.id,
            session: b.session,
            epoch: self.epoch,
            decision: st.decision,
            from: st.delivered_seq,
            row,
            event_seq,
            route: &source,
            input: &input,
        }) else {
            return;
        };
        let params = proto::turn_steer(&b.thread, &req.client_id, &input, &turn);
        let original = a.req.id;
        let conn = b.conn.clone();
        let thread = b.thread.clone();
        // An acknowledgement may arrive after turn/completed. Keep draining notes,
        // but defer the matching terminal note until the durable merge is decided.
        // Otherwise settle() could finish the original request before merge_steer().
        let steer = async {
            match conn
                .rpc
                .request("turn/steer", params, DISPATCH_TIMEOUT)
                .await
            {
                Ok(v) if v["turnId"].as_str() == Some(turn.as_str()) => Ok(()),
                Ok(_) => Err("追加并入了别的回合".to_string()),
                Err(RpcError::Remote { message, .. }) => Err(message),
                Err(_) => {
                    // 回执丢失：看当前回合里有没有这条追加。
                    let merged = binding::read_thread(&conn, &thread, true)
                        .await
                        .ok()
                        .map(|t| proto::turns(&t))
                        .and_then(|ts| ts.into_iter().find(|t| t.id == turn))
                        .is_some_and(|t| t.has_client_message(&req.client_id));
                    if merged {
                        Ok(())
                    } else {
                        Err("追加的回执丢失".to_string())
                    }
                }
            }
        };
        tokio::pin!(steer);
        let mut terminal = None;
        let mut lagged = false;
        let mut closed = false;
        let result = loop {
            tokio::select! {
                r = &mut steer => break r,
                n = b.notes.recv(), if !closed => match n {
                    Ok(n) if n.method == "turn/completed"
                        && n.params["threadId"].as_str() == Some(thread.as_str())
                        && n.params["turn"]["id"].as_str() == Some(turn.as_str()) => {
                        terminal = Some(n);
                    }
                    Ok(n) => self.on_note(b, active, n).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => lagged = true,
                    Err(broadcast::error::RecvError::Closed) => closed = true,
                },
            }
        };
        match result {
            Ok(()) => {
                let _ = self.store.merge_steer(req.id, original, &turn);
            }
            Err(message) => {
                let _ = self.store.fail_steer(req.id, &message);
            }
        }
        if let Some(n) = terminal {
            self.on_note(b, active, n).await;
        }
        if lagged && active.is_some() {
            *active = self.reconcile(b).await;
        }
    }
}

/// 中断实例主线程的当前回合（管理端）。没有进行中的回合时返回 `Ok(false)`。
pub async fn interrupt_main(store: &Store, hub: &Hub, instance: &str) -> Result<bool, String> {
    let Some(s) = store
        .main_backend_session(instance)
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let open = store
        .open_backend_requests(s.id)
        .map_err(|e| e.to_string())?;
    let Some((req, turn)) = open
        .iter()
        .find_map(|r| r.turn_id.clone().map(|t| (r.id, t)))
    else {
        return Ok(false);
    };
    let (Some(account), Some(thread)) = (s.account.as_deref(), s.thread_id.as_deref()) else {
        return Ok(false);
    };
    let conn = hub.conn(account)?;
    store.mark_interrupt_sent(req).map_err(|e| e.to_string())?;
    conn.request(
        "turn/interrupt",
        json!({"threadId": thread, "turnId": turn}),
    )
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests;
