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

/// 发现无声中断的几个时间（runtime.md“队列与优先级”）。
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// 发 `ping` 的间隔。
    ping: Duration,
    /// 等待下一帧的上限。
    idle: Duration,
    /// 一帧写入没有进展的上限。
    write: Duration,
}

const TIMING: Timing = Timing {
    ping: Duration::from_secs(15),
    idle: Duration::from_secs(45),
    write: Duration::from_secs(30),
};

/// 控制帧队列（请求、确认、心跳、拒绝的调用）的长度，满了说明写端卡住，断开重连（自定）。
const CTRL_QUEUE: usize = 1024;
/// 调用结果队列的长度。结果可能带大段输出，满了调用任务就等，不再无限堆积（自定）。
const DATA_QUEUE: usize = 32;
/// 待持久化的作业事件：每帧最多 MAX_FRAME。满了读端就暂停，积压留在 daemon 的暂存区；
/// 断开重连会让 daemon 重发全部未确认的事件，只会更慢。
const EVENT_QUEUE: usize = 16;

/// 与 daemon 帧同序的写入工作；CLI 调用需等待之前的事件已提交，
/// 但不需要在读取连接的任务中等待数据库。
#[derive(Debug)]
enum EventWork {
    Event(Frame),
    Barrier(oneshot::Sender<()>),
}
/// 每条连接同时处理的实例内 CLI 调用上限，超出的立即返回“宿主正忙”（自定）。
const MAX_CALLS: usize = 64;

pub struct Link {
    pub instance: String,
    pub epoch: i64,
    pub runtime_id: String,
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
    timing: Timing,
}

impl Link {
    pub fn new(
        instance: &str,
        epoch: i64,
        runtime_id: &str,
        launched: super::launcher::Launched,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            instance: instance.into(),
            epoch,
            runtime_id: runtime_id.into(),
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
            timing: TIMING,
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
        match launcher.bridge(&link.instance, &link.runtime_id).await {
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
        if launcher.state(&link.runtime_id).await.is_gone() {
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
        runtime_id: link.runtime_id.clone(),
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
    // 接回时握手未完成而暂停的实例，握手成功后恢复派发；阻塞区交还 Tokio 调度核心。
    if let Err(e) = store.resume_paused(&link.instance, Some(link.epoch)) {
        tracing::warn!(instance = %link.instance, "恢复暂停的实例失败：{e}");
    }
    tracing::info!(instance = %link.instance, epoch = link.epoch, conn = conn_no, protocol = version, "已连接 daemon");

    let timing = link.timing;
    let mut writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(timing.ping);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;
        let mut pings = 0u64;
        loop {
            // 每写一帧都先看控制队列。
            let f = match rx.try_recv() {
                Ok(f) => f,
                Err(_) => tokio::select! {
                    biased;
                    f = rx.recv() => match f { Some(f) => f, None => break },
                    _ = ping.tick() => {
                        pings += 1;
                        Frame::new(Msg::Ping { n: pings })
                    }
                    f = data_rx.recv() => match f { Some(f) => f, None => break },
                },
            };
            let idle = rx.is_empty() && data_rx.is_empty();
            let write = async {
                write_frame(&mut w, &f).await?;
                if idle { w.flush().await } else { Ok(()) }
            };
            if !matches!(tokio::time::timeout(timing.write, write).await, Ok(Ok(()))) {
                break;
            }
        }
    });

    // 只有一个 FIFO 写入者，确认按作业累计。队列没满时读端仍能消费心跳和请求回应；
    // 满了就等它腾出位置。写入者不等读端，失败后关闭队列，读端的发送随即返回错误。
    let (event_tx, event_rx) = mpsc::channel(EVENT_QUEUE);
    tokio::spawn(redispatch(link.clone(), store.clone()));
    let mut event_worker = tokio::spawn(persist_events(
        link.instance.clone(),
        store.clone(),
        event_rx,
        tx.clone(),
    ));
    let mut worker_done = false;
    let mut store_failed = false;
    loop {
        let f = match tokio::select! {
            biased;
            result = &mut event_worker => {
                worker_done = true;
                store_failed = !matches!(result, Ok(true));
                break;
            }
            // 写不出去就没有必要再读：对端已经断开或停住。
            _ = &mut writer => break,
            frame = tokio::time::timeout(timing.idle, read_frame(&mut r)) => match frame {
                Ok(frame) => frame,
                Err(_) => {
                    tracing::warn!(instance = %link.instance, "{} 秒没有收到 daemon 的数据，断开重连", timing.idle.as_secs());
                    break;
                }
            },
        } {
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
                // CLI 的读写（如 history、作业查询）不能越过之前收到的事件。
                let (ready, wait) = oneshot::channel();
                if event_tx.send(EventWork::Barrier(ready)).await.is_err() {
                    break;
                }
                let api = api.clone();
                let link2 = link.clone();
                let tx = data_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if wait.await.is_err() {
                        // 前面的事件没有确认提交，不执行可能有副作用的 CLI。
                        return;
                    }
                    let CallReply {
                        code,
                        stdout,
                        stderr,
                        meta,
                    } = api
                        .call(&link2.instance, link2.epoch, job, args, f.payload)
                        .await;
                    let result = Msg::CallResult {
                        req,
                        code,
                        stderr,
                        meta: meta.map(|v| *v),
                    };
                    let mut f = Frame::with(result, stdout);
                    if !f.fits() {
                        // 写不出去的帧会断开连接，其他作业和调用都受影响。
                        f = Frame::new(Msg::CallResult {
                            req,
                            code: 1,
                            stderr: "agent: 结果超过 1 MiB，没有返回。请缩小查询范围\n".into(),
                            meta: None,
                        });
                    }
                    let _ = tx.send(f).await;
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
            msg => {
                let work = EventWork::Event(Frame::with(msg, f.payload));
                if event_tx.send(work).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(event_tx);
    drop(tx);
    writer.abort();
    // 先放弃没读走的输出：远端 bridge 的退出码排在它们后面，不放弃就等不到。
    drop(r);
    let _ = child.kill().await;
    // 不允许本连接的写入和重连后的重放交错。未确认的已提交事件可幂等重放。
    if !worker_done {
        store_failed |= !matches!(event_worker.await, Ok(true));
    }
    !store_failed
}

/// 串行提交事件：一个事件失败就停止消费，绝不确认其后的累计序号。
async fn persist_events(
    instance: String,
    store: Arc<Store>,
    mut rx: mpsc::Receiver<EventWork>,
    ack: mpsc::Sender<Frame>,
) -> bool {
    while let Some(work) = rx.recv().await {
        let frame = match work {
            EventWork::Event(frame) => frame,
            EventWork::Barrier(ready) => {
                let _ = ready.send(());
                continue;
            }
        };
        let s = store.clone();
        let id = instance.clone();
        let result =
            tokio::task::spawn_blocking(move || apply_event(&s, &id, frame.msg, &frame.payload))
                .await;
        match result {
            Ok(Ok(Some((job, n)))) => {
                if ack.try_send(Frame::new(Msg::Ack { job, n })).is_err() {
                    return false;
                }
            }
            Ok(Ok(None)) => {}
            _ => {
                tracing::warn!(instance = %instance, "作业事件写入失败，不确认并断开连接");
                return false;
            }
        }
    }
    true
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
                    runtime_id: &fx.runtime_id,
                    body: "echo hi\n",
                    command: "echo hi",
                    generation: &generation,
                    upto: 0,
                    had_wake: false,
                    tool_call: None,
                    message_phase: None,
                    note: None,
                    native: None,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn event_worker_acks_in_order_and_stops_after_failed_write() {
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "script", "echo")
            .unwrap();
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let (ack, mut seen) = mpsc::channel(CTRL_QUEUE);
        let worker = tokio::spawn(persist_events(fx.id.clone(), fx.store.clone(), rx, ack));
        tx.send(EventWork::Event(Frame::with(
            output(1, 0),
            b"first".to_vec(),
        )))
        .await
        .unwrap();
        assert!(matches!(
            seen.recv().await.unwrap().msg,
            Msg::Ack { n: 1, .. }
        ));
        fx.fail_inserts("job_output");
        tx.send(EventWork::Event(Frame::with(
            output(2, 1),
            b"second".to_vec(),
        )))
        .await
        .unwrap();
        let _ = tx
            .send(EventWork::Event(Frame::with(
                output(3, 2),
                b"third".to_vec(),
            )))
            .await;
        drop(tx);
        assert!(!worker.await.unwrap());
        assert!(seen.recv().await.is_none());
        assert_eq!(
            fx.count("SELECT COUNT(*) FROM job_output WHERE instance_id=?1"),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn cli_barrier_follows_durable_event_and_drops_on_failure() {
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "script", "echo")
            .unwrap();

        for (block, fail) in [(0, false), (1, true)] {
            if fail {
                fx.fail_inserts("job_output");
            }
            let (tx, rx) = mpsc::channel(EVENT_QUEUE);
            let (ack, mut seen) = mpsc::channel(CTRL_QUEUE);
            let n = block + 1;
            let (ready, wait) = oneshot::channel();
            assert!(
                tx.try_send(EventWork::Event(Frame::with(
                    output(n, block),
                    b"synthetic".to_vec(),
                )))
                .is_ok()
            );
            assert!(tx.try_send(EventWork::Barrier(ready)).is_ok());
            drop(tx);
            let worker = tokio::spawn(persist_events(fx.id.clone(), fx.store.clone(), rx, ack));
            assert_eq!(wait.await.is_err(), fail);
            // CLI 可以在收到 barrier 后立刻读取之前的已提交记录。
            assert_eq!(
                fx.count("SELECT COUNT(*) FROM job_output WHERE instance_id=?1"),
                1,
            );
            assert_eq!(worker.await.unwrap(), !fail);
            if fail {
                assert!(seen.recv().await.is_none());
            } else {
                assert!(matches!(
                    seen.recv().await.unwrap().msg,
                    Msg::Ack { n: 1, .. }
                ));
            }
        }
    }

    /// CLI 调用执行时已经入库的输出块数。
    struct CountRows(Arc<Store>);

    #[async_trait::async_trait]
    impl HostApi for CountRows {
        async fn call(
            &self,
            instance: &str,
            _epoch: i64,
            _job: Option<String>,
            _args: Vec<String>,
            _stdin: Vec<u8>,
        ) -> CallReply {
            let n: i64 = self
                .0
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM job_output WHERE instance_id=?1",
                    [instance],
                    |r| r.get(0),
                )
                .unwrap();
            CallReply::ok(n.to_string())
        }
    }

    fn sleeper() -> Box<dyn crate::supervisor::launcher::Proc> {
        let mut cmd = tokio::process::Command::new("sleep");
        Box::new(cmd.arg("60").kill_on_drop(true).spawn().unwrap())
    }

    /// 假 daemon：握手，发一块输出并等到确认，执行 `ready`，再一口气发完 `frames`。
    /// 返回收到的确认序号和调用结果，宿主断开或收到调用结果后结束。
    async fn fake_daemon(
        rd: tokio::io::DuplexStream,
        mut wr: tokio::io::DuplexStream,
        epoch: i64,
        ready: impl FnOnce(),
        frames: Vec<Frame>,
    ) -> (Vec<u64>, Option<String>) {
        let mut rd = BufReader::new(rd);
        let hello = read_frame(&mut rd).await.unwrap().unwrap();
        assert!(matches!(hello.msg, Msg::Hello { .. }));
        let ok = Msg::HelloOk {
            version: VERSION_MAX,
            epoch,
        };
        write_frame(&mut wr, &Frame::new(ok)).await.unwrap();
        write_frame(&mut wr, &Frame::with(output(1, 0), b"first".to_vec()))
            .await
            .unwrap();
        let mut rest = Some((ready, frames, wr));
        let mut sending = None;
        let mut acks = Vec::new();
        let mut result = None;
        while let Ok(Some(f)) = read_frame(&mut rd).await {
            match f.msg {
                Msg::Ack { n, .. } => acks.push(n),
                Msg::CallResult { .. } => {
                    result = Some(String::from_utf8(f.payload).unwrap());
                    break;
                }
                _ => continue,
            }
            if let Some((ready, frames, mut wr)) = rest.take() {
                ready();
                sending = Some(tokio::spawn(async move {
                    for f in frames {
                        if write_frame(&mut wr, &f).await.is_err() {
                            break;
                        }
                    }
                    // 发完后保持打开，由宿主或测试结束连接。
                    std::future::pending::<()>().await;
                }));
            }
        }
        if let Some(s) = sending {
            s.abort();
            let _ = s.await;
        }
        (acks, result)
    }

    fn test_link(fx: &crate::testutil::Fixture) -> Arc<Link> {
        Link::new(
            &fx.id,
            fx.epoch,
            &fx.runtime_id,
            Default::default(),
            fx.store.clone(),
        )
    }

    /// 一条会话的时长：对端完成握手后，`pongs` 为真时回应 `ping`，为假时读走数据但不出声，
    /// `stuck` 为真时连读都停住。宿主先派发一段脚本，没有等到回应。
    async fn silent_session(pongs: bool, stuck: bool) -> (Duration, bool) {
        let fx = fixture();
        let mut link = Arc::into_inner(test_link(&fx)).unwrap();
        link.timing = Timing {
            ping: Duration::from_millis(100),
            idle: Duration::from_millis(match (stuck, pongs) {
                (true, _) => 60_000,
                (_, true) => 1500,
                _ => 600,
            }),
            write: Duration::from_millis(600),
        };
        let link = Arc::new(link);
        let (host_rd, mut daemon_wr) = tokio::io::duplex(4096);
        let (host_wr, daemon_rd) = tokio::io::duplex(4096);
        let epoch = fx.epoch;
        let peer = tokio::spawn(async move {
            let mut rd = BufReader::new(daemon_rd);
            let _ = read_frame(&mut rd).await.unwrap().unwrap();
            let version = VERSION_MAX;
            let ok = Frame::new(Msg::HelloOk { version, epoch });
            write_frame(&mut daemon_wr, &ok).await.unwrap();
            if stuck {
                std::future::pending::<()>().await;
            }
            while let Ok(Some(f)) = read_frame(&mut rd).await {
                if let Msg::Ping { n } = f.msg
                    && pongs
                {
                    let _ = write_frame(&mut daemon_wr, &Frame::new(Msg::Pong { n })).await;
                }
            }
        });
        let io = super::super::launcher::BridgeIo {
            child: sleeper(),
            stdin: Box::new(host_wr),
            stdout: Box::new(host_rd),
        };
        let store = fx.store.clone();
        store.job_started(&fx.id, "j1", "script", "echo").unwrap();
        let api: Arc<dyn HostApi> = Arc::new(CountRows(store.clone()));
        let sender = {
            let link = link.clone();
            tokio::spawn(async move { link.dispatch("j1", 0, &[b'x'; 16 << 10]).await })
        };
        let from = std::time::Instant::now();
        let run = session(&link, io, 1, &store, &api);
        // 应该断开的那两种平时不到一秒；上限放宽，磁盘卡住时数据库写入会很慢。
        let limit = Duration::from_secs(if pongs { 4 } else { 60 });
        let ended = tokio::time::timeout(limit, run).await;
        let took = from.elapsed();
        link.disconnect();
        peer.abort();
        // 没有等到回应的派发得到“暂不可用”，作业仍在派发中，重连后先查询。
        if ended.is_ok() {
            let r = sender.await.unwrap();
            assert!(matches!(r, Err(DriverError::Unavailable(_))), "{r:?}");
            assert_eq!(store.get_job(&fx.id, "j1").unwrap().state, "running");
        }
        (took, ended.is_ok_and(|handshook| handshook))
    }

    /// A30：连接还在但两边收不到对方的数据时，超时后断开重连；有心跳的安静连接一直留着。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_connection_is_dropped() {
        let ((quiet, a), (stuck, b), (alive, c)) = tokio::join!(
            silent_session(false, false),
            silent_session(false, true),
            silent_session(true, false),
        );
        assert!(a && quiet >= Duration::from_millis(500), "{quiet:?}");
        assert!(b && stuck >= Duration::from_millis(500), "{stuck:?}");
        assert!(!c && alive >= Duration::from_secs(4), "{alive:?}");
    }

    /// 数据库变慢、待写入的事件超过队列长度时，读端暂停等待，不断开；之后全部按序
    /// 确认，排在输出后面的 CLI 调用看得到前面的全部输出。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_event_queue_pauses_reading_without_disconnect() {
        const N: u64 = EVENT_QUEUE as u64 * 6;
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "script", "echo")
            .unwrap();
        let mut frames: Vec<_> = (2..=N)
            .map(|n| Frame::with(output(n, n - 1), vec![b'x'; 1024]))
            .collect();
        frames.push(Frame::new(Msg::Call {
            req: 1,
            job: None,
            args: vec!["count".into()],
        }));
        // 占住唯一的数据库连接，直到后面的输出早已填满队列。
        let store = fx.store.clone();
        let stall = move || {
            let (held, wait) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _conn = store.conn();
                held.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(300));
            });
            wait.recv().unwrap();
        };
        let (stdin, rd) = tokio::io::duplex(1 << 20);
        let (wr, stdout) = tokio::io::duplex(1 << 20);
        let daemon = tokio::spawn(fake_daemon(rd, wr, fx.epoch, stall, frames));
        let io = crate::supervisor::launcher::BridgeIo {
            child: sleeper(),
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
        };
        let api: Arc<dyn HostApi> = Arc::new(CountRows(fx.store.clone()));
        let link = test_link(&fx);
        let ok = tokio::time::timeout(
            Duration::from_secs(20),
            session(&link, io, 1, &fx.store, &api),
        )
        .await
        .expect("session stuck");
        let (acks, result) = daemon.await.unwrap();
        assert_eq!(acks, (1..=N).collect::<Vec<_>>());
        assert_eq!(result, Some(N.to_string()));
        assert!(ok, "a slow database is not a connection failure");
    }

    /// 读端暂停时写库失败：会话结束并报告失败，不再确认。实例在远端节点上时，
    /// 没有读走的输出不能挡住结束 bridge。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_write_ends_a_paused_remote_session() {
        use crate::node::procstream;
        let fx = fixture();
        fx.store
            .job_started(&fx.id, "j1", "script", "echo")
            .unwrap();
        let frames = (2..=EVENT_QUEUE as u64 * 6)
            .map(|n| Frame::with(output(n, n - 1), vec![b'x'; crate::protocol::CHUNK]))
            .collect();
        let (host, node) = tokio::io::duplex(256 * 1024);
        // 两个方向各一条管道：节点结束进程时放掉输入端，假 daemon 随即退出。
        let (stdin, rd) = tokio::io::duplex(64 * 1024);
        let (wr, stdout) = tokio::io::duplex(64 * 1024);
        tokio::spawn(procstream::serve(
            node,
            sleeper(),
            Box::new(stdin),
            Box::new(stdout),
            None,
        ));
        let store = fx.store.clone();
        let id = fx.id.clone();
        let epoch = fx.epoch;
        let fx = Arc::new(fx);
        let fx2 = fx.clone();
        let daemon = tokio::spawn(fake_daemon(
            rd,
            wr,
            epoch,
            move || fx2.fail_inserts("job_output"),
            frames,
        ));
        let r = procstream::split(host);
        let io = crate::supervisor::launcher::BridgeIo {
            child: r.child,
            stdin: r.stdin,
            stdout: r.stdout,
        };
        let api: Arc<dyn HostApi> = Arc::new(CountRows(store.clone()));
        let link = test_link(&fx);
        let ok = tokio::time::timeout(Duration::from_secs(20), session(&link, io, 1, &store, &api))
            .await
            .expect("session stuck behind unread output");
        assert!(!ok, "failed write must back off");
        let (acks, _) = daemon.await.unwrap();
        assert_eq!(acks, vec![1]);
        let rows: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM job_output WHERE instance_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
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
