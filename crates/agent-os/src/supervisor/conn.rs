//! 宿主侧的 daemon 连接（03）。每个运行中的实例一条：打开 bridge、握手、
//! 读取作业事件并在写入数据库后确认、转发派发与查询、处理实例内 CLI 的请求。
//! 握手后查询本代派发中的脚本，daemon 不认识的用原作业号补发（04）。
//! 连接中断后按退避重建；沙箱已经停止且不是宿主要求的，报告沙箱意外停止。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{mpsc, oneshot, watch};

use crate::protocol::{Frame, JobInfo, Msg, VERSION_MAX, VERSION_MIN, read_frame, write_frame};
use crate::store::{Store, StoreError};

use super::launcher::Launcher;
use super::{CallReply, DriverError, HostApi, SupEvent};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// 控制帧队列（请求、确认、心跳、拒绝的调用）的长度，满了说明写端卡住，断开重连（自定）。
const CTRL_QUEUE: usize = 1024;
/// 调用结果队列的长度。结果可能带大段输出，满了调用任务就等，不再无限堆积（自定）。
const DATA_QUEUE: usize = 32;
/// 每条连接同时处理的实例内 CLI 调用上限，超出的立即返回“宿主正忙”（自定）。
const MAX_CALLS: usize = 64;

pub struct Link {
    pub instance: String,
    pub epoch: i64,
    pub runsc_id: String,
    /// 启动或接回时启动器报告的信息（网络地址、工具版本）。
    pub launched: super::launcher::Launched,
    store: Arc<Store>,
    out: Mutex<Option<mpsc::Sender<Frame>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Msg>>>,
    next_req: AtomicU64,
    /// 是否已握手。
    state: watch::Sender<bool>,
    stopping: AtomicBool,
    alive: AtomicBool,
    /// 最近一次握手被拒绝的原因。
    refused: Mutex<Option<String>>,
    /// 当前连接协商出的协议版本，未连接时为 0。
    protocol: AtomicU32,
}

impl Link {
    pub fn new(
        instance: &str,
        epoch: i64,
        runsc_id: &str,
        launched: super::launcher::Launched,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            instance: instance.into(),
            epoch,
            runsc_id: runsc_id.into(),
            launched,
            store,
            out: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_req: AtomicU64::new(0),
            state: watch::channel(false).0,
            stopping: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            refused: Mutex::new(None),
            protocol: AtomicU32::new(0),
        })
    }

    /// 与 daemon 协商出的协议版本。
    pub fn protocol(&self) -> Option<u32> {
        match self.protocol.load(Ordering::SeqCst) {
            0 => None,
            v => Some(v),
        }
    }

    /// daemon 拒绝握手时的原因，含双方支持的协议范围。
    pub fn refused(&self) -> Option<String> {
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        *self.state.borrow()
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// 宿主要求停止：之后沙箱停止不算 PID 1 退出，连接不再重建。
    pub fn begin_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    pub fn mark_dead(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.stopping.store(true, Ordering::SeqCst);
        self.disconnect();
    }

    fn disconnect(&self) {
        *self.out.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.protocol.store(0, Ordering::SeqCst);
        self.state.send_replace(false);
        // 丢弃发送端，等待中的请求得到“连接中断”。
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn send(&self, f: Frame) -> Result<(), DriverError> {
        // 先固定本次连接，再检查派发是否仍有效。不能跨重连把旧请求投给新进程。
        let tx = self
            .out
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(DriverError::Unavailable("实例连接不可用".into()))?;
        if let Msg::Dispatch { job, .. } = &f.msg {
            let current = self
                .store
                .get_job(&self.instance, job)
                .map_err(|e| DriverError::Unavailable(e.to_string()))?;
            if current.epoch != self.epoch || current.state != "running" {
                return Err(DriverError::Unavailable("作业已结算".into()));
            }
        }
        tx.try_send(f).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => {
                DriverError::Unavailable("连接发送队列已满".into())
            }
            mpsc::error::TrySendError::Closed(_) => DriverError::Unavailable("连接中断".into()),
        })
    }

    /// 等待握手完成。
    pub async fn connected(&self, timeout: Duration) -> bool {
        let mut rx = self.state.subscribe();
        let res = tokio::time::timeout(timeout, async {
            loop {
                if *rx.borrow_and_update() {
                    return true;
                }
                if !self.is_alive() || rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await;
        res.unwrap_or(false)
    }

    async fn request(&self, make: impl Fn(u64) -> Msg, payload: &[u8]) -> Result<Msg, DriverError> {
        if !self.connected(REQUEST_TIMEOUT).await {
            return Err(DriverError::Unavailable("实例连接不可用".into()));
        }
        let req = self.next_req.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req, tx);
        if let Err(e) = self.send(Frame::with(make(req), payload.to_vec())) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req);
            return Err(e);
        }
        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(m)) => Ok(m),
            Ok(Err(_)) => Err(DriverError::Unavailable("连接中断".into())),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req);
                Err(DriverError::Timeout)
            }
        }
    }

    /// 派发一段脚本。连接中断时不在这里重试：重连后由 `redispatch` 先查询，
    /// daemon 不认识的才用原作业号补发。daemon 按作业号和内容去重。
    pub async fn dispatch(
        &self,
        job: &str,
        decision: i64,
        script: &[u8],
    ) -> Result<JobInfo, DriverError> {
        match self
            .request(
                |req| Msg::Dispatch {
                    req,
                    job: job.into(),
                    epoch: self.epoch,
                    decision,
                },
                script,
            )
            .await?
        {
            Msg::Dispatched {
                error: None,
                info: Some(info),
                ..
            } => Ok(info),
            Msg::Dispatched { error, .. } => Err(DriverError::Failed(
                error.unwrap_or_else(|| "rejected".into()),
            )),
            other => Err(DriverError::Failed(format!("意外的回应 {other:?}"))),
        }
    }

    pub async fn query(&self, job: &str) -> Result<Option<JobInfo>, DriverError> {
        match self
            .request(
                |req| Msg::Query {
                    req,
                    job: job.into(),
                },
                &[],
            )
            .await?
        {
            Msg::JobState { info, .. } => Ok(info),
            other => Err(DriverError::Failed(format!("意外的回应 {other:?}"))),
        }
    }

    pub async fn cancel(&self, job: &str) -> Result<Option<JobInfo>, DriverError> {
        match self
            .request(
                |req| Msg::Cancel {
                    req,
                    job: job.into(),
                },
                &[],
            )
            .await?
        {
            Msg::JobState { info, .. } => Ok(info),
            other => Err(DriverError::Failed(format!("意外的回应 {other:?}"))),
        }
    }
}

/// 连接的生命周期任务：建立 bridge、处理一次会话、退避重建，直到宿主停止
/// 实例或沙箱自行停止。
pub async fn run(
    link: Arc<Link>,
    launcher: Arc<dyn Launcher>,
    store: Arc<Store>,
    api: Arc<dyn HostApi>,
    events: mpsc::UnboundedSender<SupEvent>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut conn_no = 0u64;
    loop {
        if link.stopping.load(Ordering::SeqCst) {
            break;
        }
        conn_no += 1;
        match launcher.bridge(&link.instance, &link.runsc_id).await {
            Ok(io) => {
                let handshook = session(&link, io, conn_no, &store, &api).await;
                if handshook {
                    backoff = Duration::from_secs(1);
                }
            }
            Err(e) => tracing::debug!(instance = %link.instance, "bridge：{e}"),
        }
        link.disconnect();
        if link.stopping.load(Ordering::SeqCst) {
            break;
        }
        if launcher.state(&link.runsc_id).await.is_gone() {
            tracing::warn!(instance = %link.instance, epoch = link.epoch, "沙箱已停止");
            link.mark_dead();
            let _ = events.send(SupEvent::Exited {
                instance: link.instance.clone(),
                epoch: link.epoch,
            });
            break;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// 一次会话。完成了握手且没有因写库失败而断开时返回真，用来复位重连退避。
async fn session(
    link: &Arc<Link>,
    io: super::launcher::BridgeIo,
    conn_no: u64,
    store: &Arc<Store>,
    api: &Arc<dyn HostApi>,
) -> bool {
    let super::launcher::BridgeIo {
        mut child,
        stdin,
        stdout,
    } = io;
    let mut r = BufReader::new(stdout);
    let mut w = BufWriter::new(stdin);
    let hello = Frame::new(Msg::Hello {
        instance: link.instance.clone(),
        epoch: link.epoch,
        runsc_id: link.runsc_id.clone(),
        conn: conn_no,
        min: VERSION_MIN,
        max: VERSION_MAX,
    });
    if write_frame(&mut w, &hello).await.is_err() || w.flush().await.is_err() {
        let _ = child.kill().await;
        return false;
    }
    let version = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame(&mut r)).await {
        Ok(Ok(Some(Frame {
            msg: Msg::HelloOk { epoch, version },
            ..
        }))) if epoch == link.epoch && (VERSION_MIN..=VERSION_MAX).contains(&version) => version,
        Ok(Ok(Some(Frame {
            msg: Msg::HelloOk { version, .. },
            ..
        }))) if !(VERSION_MIN..=VERSION_MAX).contains(&version) => {
            // daemon 选了宿主不支持的版本：按协议错误断开（runtime.md 帧协议）。
            tracing::warn!(instance = %link.instance, version, "daemon 选择了宿主不支持的协议版本");
            *link.refused.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                "daemon 选择了宿主不支持的协议版本 {version}（宿主 {VERSION_MIN}–{VERSION_MAX}），重启实例后换用当前工具"
            ));
            let _ = child.kill().await;
            return false;
        }
        Ok(Ok(Some(Frame {
            msg: Msg::HelloErr { reason, min, max },
            ..
        }))) => {
            tracing::warn!(instance = %link.instance, "握手被拒绝：{reason}");
            *link.refused.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                "{reason}（daemon {min}–{max}，宿主 {VERSION_MIN}–{VERSION_MAX}），重启实例后换用当前工具"
            ));
            let _ = child.kill().await;
            return false;
        }
        _ => {
            let _ = child.kill().await;
            return false;
        }
    };
    // 宿主发往 daemon 的帧分两个有界队列：控制帧优先，调用结果其次（03，与 daemon 侧
    // 对称）。
    let (tx, mut rx) = mpsc::channel::<Frame>(CTRL_QUEUE);
    let (data_tx, mut data_rx) = mpsc::channel::<Frame>(DATA_QUEUE);
    let calls = Arc::new(tokio::sync::Semaphore::new(MAX_CALLS));
    *link.out.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
    *link.refused.lock().unwrap_or_else(|e| e.into_inner()) = None;
    link.protocol.store(version, Ordering::SeqCst);
    link.state.send_replace(true);
    // 接回时握手未完成而暂停的实例，握手成功后恢复派发。
    if let Err(e) = store.resume_paused(&link.instance, Some(link.epoch)) {
        tracing::warn!(instance = %link.instance, "恢复暂停的实例失败：{e}");
    }
    tracing::info!(instance = %link.instance, epoch = link.epoch, conn = conn_no, protocol = version, "已连接 daemon");
    tokio::spawn(redispatch(link.clone(), store.clone()));

    let writer = tokio::spawn(async move {
        loop {
            // 每写一帧都先看控制队列。
            let f = match rx.try_recv() {
                Ok(f) => f,
                Err(_) => tokio::select! {
                    biased;
                    f = rx.recv() => match f { Some(f) => f, None => break },
                    f = data_rx.recv() => match f { Some(f) => f, None => break },
                },
            };
            if write_frame(&mut w, &f).await.is_err() {
                break;
            }
            if rx.is_empty() && data_rx.is_empty() && w.flush().await.is_err() {
                break;
            }
        }
    });

    let mut store_failed = false;
    loop {
        let f = match read_frame(&mut r).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(instance = %link.instance, "连接读取失败：{e}");
                break;
            }
        };
        match f.msg {
            Msg::Dispatched { req, .. } | Msg::JobState { req, .. } => {
                let tx = link
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req);
                if let Some(tx) = tx {
                    let _ = tx.send(f.msg);
                }
            }
            Msg::Call { req, job, args } => {
                let Ok(permit) = calls.clone().try_acquire_owned() else {
                    let busy = Frame::new(Msg::CallResult {
                        req,
                        code: 1,
                        stderr: format!(
                            "宿主正忙：同时进行的 agent 调用超过 {MAX_CALLS} 个，请稍后再试\n"
                        ),
                        meta: None,
                    });
                    if tx.try_send(busy).is_err() {
                        tracing::warn!(instance = %link.instance, "控制帧队列已满，断开连接");
                        break;
                    }
                    continue;
                };
                let api = api.clone();
                let link2 = link.clone();
                let tx = data_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let CallReply {
                        code,
                        stdout,
                        stderr,
                        meta,
                    } = api
                        .call(&link2.instance, link2.epoch, job, args, f.payload)
                        .await;
                    let _ = tx
                        .send(Frame::with(
                            Msg::CallResult {
                                req,
                                code,
                                stderr,
                                meta,
                            },
                            stdout,
                        ))
                        .await;
                });
            }
            Msg::Ping { n } => {
                if tx.try_send(Frame::new(Msg::Pong { n })).is_err() {
                    tracing::warn!(instance = %link.instance, "控制帧队列已满，断开连接");
                    break;
                }
            }
            Msg::Pong { .. } => {}
            Msg::Error { message } => {
                tracing::warn!(instance = %link.instance, "daemon 报告：{message}");
            }
            msg => match apply_event(store, &link.instance, msg, &f.payload) {
                Ok(Some((job, n))) => {
                    // 确认丢了 daemon 会重发事件；队列满说明写端卡住，断开重连。
                    if tx.try_send(Frame::new(Msg::Ack { job, n })).is_err() {
                        tracing::warn!(instance = %link.instance, "控制帧队列已满，断开连接");
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    // 不确认，也不再处理本连接上的后续事件：确认是按作业累计的，
                    // 确认后面的事件会让 daemon 一并释放这条没写进去的。断开后按退避
                    // 重连，daemon 在新连接上重发所有未确认事件。
                    tracing::warn!(instance = %link.instance, "作业事件写入失败，不确认并断开连接：{e}");
                    store_failed = true;
                    break;
                }
            },
        }
    }
    drop(tx);
    writer.abort();
    let _ = child.kill().await;
    !store_failed
}

/// 握手后核对本代尚未结算的作业（04）。一代只有一个 daemon，它不认识的脚本就是
/// 没有收到过的，用原作业号补发；认识的由 daemon 在新连接上重发未确认的事件。
/// 连接再次中断时停止，下一次握手后重做。
async fn redispatch(link: Arc<Link>, store: Arc<Store>) {
    let pending = match store.unsettled_jobs(&link.instance, link.epoch) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(instance = %link.instance, "读取派发中的脚本失败：{e}");
            return;
        }
    };
    for p in pending {
        match link.query(&p.job).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(instance = %link.instance, job = %p.job, "查询作业失败：{e}");
                return;
            }
        }
        let Some((decision, body)) = p.script else {
            // 不是宿主派发的脚本（旧版本留下的本机作业），无从补发。
            if let Err(e) = store.settle_unknown_job(&link.instance, &p.job) {
                tracing::warn!(instance = %link.instance, job = %p.job, "结算作业失败：{e}");
            }
            continue;
        };
        match link.dispatch(&p.job, decision, &body).await {
            Ok(_) => {
                tracing::info!(instance = %link.instance, job = %p.job, "已按原作业号补发脚本")
            }
            Err(DriverError::Failed(reason)) => {
                let _ = store.cancel_dispatch(&link.instance, &p.job, &reason);
            }
            Err(e) => {
                tracing::debug!(instance = %link.instance, job = %p.job, "补发失败：{e}");
                return;
            }
        }
    }
}

/// 把一个作业事件写入数据库。提交成功后返回需要确认的 `(作业, n)`；重复投递的
/// 事件写入是幂等的，确认已经持久化后同样返回，可以再次确认。写入失败返回错误，
/// 调用方不确认。
fn apply_event(
    store: &Store,
    instance: &str,
    msg: Msg,
    payload: &[u8],
) -> Result<Option<(String, u64)>, StoreError> {
    let (job, n, res) = match msg {
        Msg::Output {
            job,
            n,
            block,
            stream,
        } => {
            let r = store.append_job_output(instance, &job, block as i64, stream.as_str(), payload);
            (job, n, r)
        }
        Msg::Gap { job, n, from, to } => {
            let r = store.job_gap(instance, &job, from as i64, to as i64);
            (job, n, r)
        }
        Msg::TopExit {
            job,
            n,
            exit,
            signal,
            cursor,
            late,
            ..
        } => {
            let r =
                store.job_top_exit(instance, &job, exit, signal.as_deref(), cursor as i64, late);
            (job, n, r)
        }
        other => {
            tracing::debug!(instance, "忽略消息 {other:?}");
            return Ok(None);
        }
    };
    if let Err(e) = res {
        tracing::warn!(instance, job = %job, n, "作业事件写入失败：{e}");
        return Err(e);
    }
    Ok(Some((job, n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Stream;
    use crate::testutil::fixture;

    /// 重连后补发（03、A27）：派发中的脚本带原文和决策代号；不是宿主派发的作业
    /// 无从补发，结算为 unknown，重复结算只记一次。
    #[test]
    fn unsettled_jobs_carry_dispatching_scripts() {
        let fx = fixture();
        let s = &fx.store;
        let id = &fx.id;
        let decision = s.get_instance(id).unwrap().decision;
        let generation = serde_json::json!({"text": "x"});
        let p = s
            .prepare_dispatch(
                id,
                &crate::runtime::store_ext::Dispatch {
                    epoch: fx.epoch,
                    decision,
                    runsc_id: &fx.runsc_id,
                    body: "echo hi\n",
                    command: "echo hi",
                    generation: &generation,
                    upto: 0,
                    had_wake: false,
                    tool_call: None,
                    message_phase: None,
                },
            )
            .unwrap()
            .unwrap();
        s.job_started(id, "c1", "command", "sleep").unwrap();

        let u = s.unsettled_jobs(id, fx.epoch).unwrap();
        assert_eq!(u.len(), 2);
        let script = u.iter().find(|u| u.job == p.job_id).unwrap();
        assert_eq!(script.script, Some((decision, b"echo hi\n".to_vec())));
        let other = u.iter().find(|u| u.job == "c1").unwrap();
        assert_eq!(other.script, None);
        assert!(s.unsettled_jobs(id, fx.epoch + 1).unwrap().is_empty());

        for _ in 0..2 {
            s.settle_unknown_job(id, "c1").unwrap();
        }
        let lost = s.get_job(id, "c1").unwrap();
        assert_eq!(lost.signal.as_deref(), Some("unknown"));
        assert_ne!(lost.state, "running");
        assert_eq!(s.unsettled_jobs(id, fx.epoch).unwrap().len(), 1);
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM timeline WHERE instance_id=?1 AND type='job'"),
            1
        );
    }

    fn output(n: u64, block: u64) -> Msg {
        Msg::Output {
            job: "j1".into(),
            n,
            block,
            stream: Stream::Stdout,
        }
    }

    /// 审查 P1：输出写入回滚时不能确认，否则 daemon 会释放没有持久化的块。
    #[test]
    fn failed_write_is_not_acked() {
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "script", "echo")
            .unwrap();
        fx.fail_inserts("job_output");
        let r = apply_event(&fx.store, &fx.id, output(7, 0), b"synthetic\n");
        assert!(r.is_err(), "acked a rolled-back write: {r:?}");
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM job_output WHERE instance_id=?1"),
            0
        );
        // 存储恢复后 daemon 在新连接上重发，写入成功才确认；再次重发同一事件仍确认。
        fx.heal("job_output");
        let r = apply_event(&fx.store, &fx.id, output(7, 0), b"synthetic\n").unwrap();
        assert_eq!(r, Some(("j1".to_string(), 7)));
        let r = apply_event(&fx.store, &fx.id, output(7, 0), b"synthetic\n").unwrap();
        assert_eq!(r, Some(("j1".to_string(), 7)));
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM job_output WHERE instance_id=?1"),
            1
        );
    }

    /// 顶层退出写入失败时同样不确认，作业不会被 daemon 当作已交付而丢失终态。
    #[test]
    fn failed_top_exit_is_not_acked() {
        let fx = fixture();
        fx.store.job_started(&fx.id, "j1", "job", "sleep").unwrap();
        fx.fail_inserts("timeline");
        let exit = |n| Msg::TopExit {
            job: "j1".into(),
            n,
            exit: Some(0),
            signal: None,
            cursor: 0,
            syntax: false,
            late: false,
        };
        assert!(apply_event(&fx.store, &fx.id, exit(3), b"").is_err());
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM jobs WHERE instance_id=?1 AND state='running'"),
            1
        );
        fx.heal("timeline");
        assert_eq!(
            apply_event(&fx.store, &fx.id, exit(3), b"").unwrap(),
            Some(("j1".to_string(), 3))
        );
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM jobs WHERE instance_id=?1 AND state='done'"),
            1
        );
    }
}
