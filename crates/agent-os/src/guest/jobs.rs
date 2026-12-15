//! 作业表：进程组、输出块、未确认事件的暂存与重发、常驻作业的退避重启。
//!
//! 所有状态在一把短锁里。读输出、等子进程退出、退避都是单独的任务，
//! 拿到结果后加锁更新状态，再唤醒发送任务。

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use super::reaper::{Exit, Reaper};
use crate::protocol::{BootState, CHUNK, Frame, JobInfo, Msg, Stream};

/// 未确认输出的总上限。
pub const SPOOL_LIMIT: usize = 16 << 20;
/// 未确认终态的作业数上限，超过后拒绝新作业。
pub const UNACKED_LIMIT: usize = 1024;
/// 顶层进程退出后对管道的补读时间。
const DRAIN: Duration = Duration::from_millis(50);
/// 取消与停止时 `SIGTERM` 到 `SIGKILL` 的间隔。
pub const KILL_GRACE: Duration = Duration::from_secs(5);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const BACKOFF_RESET: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 宿主派发的脚本。
    Script,
    /// `agent job start`。
    Command,
    /// 启动脚本。
    Boot,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Script => "script",
            Kind::Command => "command",
            Kind::Boot => "boot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 进程在运行（或正在做语法检查）。
    Running,
    /// 常驻作业等待重启。
    Backoff,
    /// 顶层已退出，管道可能仍有写端。
    Exited,
    /// 所有写端已关闭。
    Done,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Running => "running",
            Phase::Backoff => "backoff",
            Phase::Exited => "exited",
            Phase::Done => "done",
        }
    }
}

struct Event {
    n: u64,
    /// 全局创建顺序，重连后按它重发。
    order: u64,
    frame: Frame,
    /// 输出事件的块序号。
    block: Option<u64>,
}

pub struct Job {
    pub id: String,
    pub kind: Kind,
    pub command: String,
    restart: bool,
    digest: Option<[u8; 32]>,
    phase: Phase,
    stopping: bool,
    run: u32,
    pgid: Option<i32>,
    exit: Option<Exit>,
    /// 当前打开的输出管道数（各次运行合计）。
    open: u32,
    next_block: u64,
    next_n: u64,
    acked: u64,
    events: VecDeque<Event>,
    backoff: Duration,
    run_started: Instant,
}

impl Job {
    fn info(&self) -> JobInfo {
        JobInfo {
            job: self.id.clone(),
            kind: self.kind.as_str().into(),
            command: self.command.clone(),
            state: self.phase.as_str().into(),
            run: self.run,
            exit: self.exit.and_then(|e| e.code),
            signal: self.exit.and_then(|e| e.signal_name()),
            next_block: self.next_block,
        }
    }

    fn terminal_unacked(&self) -> bool {
        matches!(self.phase, Phase::Exited | Phase::Done) && !self.events.is_empty()
    }
}

/// 进程的执行环境。
#[derive(Clone)]
pub struct Env {
    pub workspace: PathBuf,
    pub bash: PathBuf,
    pub scripts: PathBuf,
    /// 固定的环境变量（不含 `AGENT_JOB`）。
    pub vars: Vec<(String, String)>,
}

pub struct State {
    pub jobs: BTreeMap<String, Job>,
    pub epoch: i64,
    pub next_cli: u64,
    pub boot: BootState,
    spool: usize,
    order: u64,
    /// 本连接待发送的数据事件：(作业, 事件序号)。
    queue: VecDeque<(String, u64)>,
    /// 当前连接已发出的最大事件序号，按作业。
    sent: BTreeMap<String, u64>,
}

#[derive(Clone)]
pub struct Jobs {
    st: Arc<Mutex<State>>,
    pub notify: Arc<Notify>,
    reaper: Reaper,
    pub env: Arc<Env>,
}

impl Jobs {
    pub fn new(epoch: i64, reaper: Reaper, env: Env) -> Self {
        Self {
            st: Arc::new(Mutex::new(State {
                jobs: BTreeMap::new(),
                epoch,
                next_cli: 0,
                boot: BootState::None,
                spool: 0,
                order: 0,
                queue: VecDeque::new(),
                sent: BTreeMap::new(),
            })),
            notify: Arc::new(Notify::new()),
            reaper,
            env: Arc::new(env),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- 事件与暂存 ----

    fn push(&self, st: &mut State, job: &str, make: impl FnOnce(u64) -> Msg, payload: Vec<u8>) {
        let Some(j) = st.jobs.get_mut(job) else {
            return;
        };
        j.next_n += 1;
        let n = j.next_n;
        st.order += 1;
        let block = match make(n) {
            m @ Msg::Output { .. } => {
                let b = match &m {
                    Msg::Output { block, .. } => *block,
                    _ => unreachable!(),
                };
                st.spool += payload.len();
                let j = st.jobs.get_mut(job).expect("job");
                j.events.push_back(Event {
                    n,
                    order: st.order,
                    frame: Frame::with(m, payload),
                    block: Some(b),
                });
                Some(b)
            }
            m => {
                let j = st.jobs.get_mut(job).expect("job");
                j.events.push_back(Event {
                    n,
                    order: st.order,
                    frame: Frame::with(m, payload),
                    block: None,
                });
                None
            }
        };
        st.queue.push_back((job.to_string(), n));
        if block.is_some() {
            self.enforce_limit(st);
        }
        self.notify.notify_one();
    }

    /// 暂存超过上限时，把最早的未确认输出换成缺失区间。
    fn enforce_limit(&self, st: &mut State) {
        while st.spool > SPOOL_LIMIT {
            let mut oldest: Option<(u64, String)> = None;
            for (id, j) in &st.jobs {
                if let Some(e) = j
                    .events
                    .iter()
                    .find(|e| e.block.is_some() && !e.frame.payload.is_empty())
                    && oldest.as_ref().is_none_or(|(o, _)| e.order < *o)
                {
                    oldest = Some((e.order, id.clone()));
                }
            }
            let Some((order, id)) = oldest else {
                break;
            };
            let j = st.jobs.get_mut(&id).expect("job");
            let e = j
                .events
                .iter_mut()
                .find(|e| e.order == order)
                .expect("event");
            let b = e.block.expect("block");
            st.spool -= e.frame.payload.len();
            e.frame = Frame::new(Msg::Gap {
                job: id.clone(),
                n: e.n,
                from: b,
                to: b,
            });
            e.block = None;
        }
    }

    /// 宿主确认：释放该作业序号不大于 `n` 的事件。
    pub fn ack(&self, job: &str, n: u64) {
        let mut st = self.lock();
        let mut freed = 0;
        if let Some(j) = st.jobs.get_mut(job) {
            j.acked = j.acked.max(n);
            while j.events.front().is_some_and(|e| e.n <= n) {
                let e = j.events.pop_front().expect("event");
                freed += e.frame.payload.len() * usize::from(e.block.is_some());
            }
        }
        st.spool -= freed;
    }

    /// 新连接握手成功：按创建顺序重发所有未确认事件。
    pub fn reset_queue(&self) {
        let mut st = self.lock();
        let mut all: Vec<(u64, String, u64)> = st
            .jobs
            .values()
            .flat_map(|j| j.events.iter().map(|e| (e.order, j.id.clone(), e.n)))
            .collect();
        all.sort();
        st.queue = all.into_iter().map(|(_, j, n)| (j, n)).collect();
        st.sent.clear();
        drop(st);
        self.notify.notify_one();
    }

    /// 取出下一个待发送的数据事件。
    pub fn next_event(&self) -> Option<Frame> {
        let mut st = self.lock();
        while let Some((job, n)) = st.queue.pop_front() {
            if st.sent.get(&job).is_some_and(|s| *s >= n) {
                continue;
            }
            let Some(f) = st
                .jobs
                .get(&job)
                .and_then(|j| j.events.iter().find(|e| e.n == n))
                .map(|e| e.frame.clone())
            else {
                continue;
            };
            st.sent.insert(job, n);
            return Some(f);
        }
        None
    }

    /// 本地暂存中块序号大于 `after` 的输出，用于 `agent job read`。
    pub fn spooled(&self, job: &str, after: u64) -> Vec<(u64, Stream, Vec<u8>)> {
        let st = self.lock();
        let Some(j) = st.jobs.get(job) else {
            return Vec::new();
        };
        j.events
            .iter()
            .filter_map(|e| match &e.frame.msg {
                Msg::Output { block, stream, .. } if *block > after => {
                    Some((*block, *stream, e.frame.payload.clone()))
                }
                _ => None,
            })
            .collect()
    }

    pub fn info(&self, job: &str) -> Option<JobInfo> {
        self.lock().jobs.get(job).map(Job::info)
    }

    pub fn list(&self) -> Vec<JobInfo> {
        self.lock().jobs.values().map(Job::info).collect()
    }

    fn unacked_terminal(st: &State) -> usize {
        st.jobs.values().filter(|j| j.terminal_unacked()).count()
    }

    // ---- 作业 ----

    fn insert(
        &self,
        st: &mut State,
        id: &str,
        kind: Kind,
        command: String,
        restart: bool,
        digest: Option<[u8; 32]>,
    ) {
        st.jobs.insert(
            id.to_string(),
            Job {
                id: id.to_string(),
                kind,
                command,
                restart,
                digest,
                phase: Phase::Running,
                stopping: false,
                run: 0,
                pgid: None,
                exit: None,
                open: 0,
                next_block: 1,
                next_n: 0,
                acked: 0,
                events: VecDeque::new(),
                backoff: BACKOFF_MIN,
                run_started: Instant::now(),
            },
        );
    }

    /// 宿主派发的脚本。返回 `Err` 为不接收的原因。
    pub fn dispatch(&self, id: &str, script: Vec<u8>) -> Result<JobInfo, String> {
        let digest: [u8; 32] = Sha256::digest(&script).into();
        let mut st = self.lock();
        if let Some(j) = st.jobs.get(id) {
            if j.digest == Some(digest) {
                return Ok(j.info());
            }
            return Err("conflict".into());
        }
        if Self::unacked_terminal(&st) >= UNACKED_LIMIT {
            return Err("busy".into());
        }
        let command = first_line(&script);
        self.insert(&mut st, id, Kind::Script, command, false, Some(digest));
        let info = st.jobs[id].info();
        drop(st);
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move { this.run_script(id, script).await });
        Ok(info)
    }

    /// `agent job start`。
    pub fn start_command(
        &self,
        argv: Vec<String>,
        restart: bool,
        cwd: Option<PathBuf>,
    ) -> Result<String, String> {
        let mut st = self.lock();
        if Self::unacked_terminal(&st) >= UNACKED_LIMIT {
            return Err("未确认的作业终态过多，暂不能创建作业".into());
        }
        st.next_cli += 1;
        let id = format!("c{}.{}", st.epoch, st.next_cli);
        let command = shell_words(&argv);
        self.insert(&mut st, &id, Kind::Command, command.clone(), restart, None);
        self.push(
            &mut st,
            &id,
            |n| Msg::JobStarted {
                job: id.clone(),
                n,
                kind: Kind::Command.as_str().into(),
                command,
                restart,
            },
            Vec::new(),
        );
        drop(st);
        let cwd = cwd.unwrap_or_else(|| self.env.workspace.clone());
        self.start_run(&id, argv, cwd, None)
            .map_err(|e| format!("无法启动：{e}"))?;
        Ok(id)
    }

    /// 启动脚本 `b<代次>`。
    pub fn start_boot(&self, program: &Path) {
        let mut st = self.lock();
        let id = format!("b{}", st.epoch);
        let command = program.display().to_string();
        self.insert(&mut st, &id, Kind::Boot, command.clone(), false, None);
        self.push(
            &mut st,
            &id,
            |n| Msg::JobStarted {
                job: id.clone(),
                n,
                kind: Kind::Boot.as_str().into(),
                command,
                restart: false,
            },
            Vec::new(),
        );
        st.boot = BootState::Running { job: id.clone() };
        drop(st);
        let ws = self.env.workspace.clone();
        if let Err(e) = self.start_run(&id, vec![program.display().to_string()], ws, None) {
            eprintln!("agent init: 启动脚本无法运行：{e}");
        }
    }

    async fn run_script(&self, id: String, script: Vec<u8>) {
        let path = self.env.scripts.join(&id);
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&path)?;
            f.write_all(&script)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            self.fail_before_run(&id, format!("agent init: 无法保存脚本：{e}\n"));
            return;
        }
        let bash = self.env.bash.display().to_string();
        // 语法检查：只做 bash -n，不执行。
        let check = vec![
            bash.clone(),
            "--noprofile".into(),
            "--norc".into(),
            "-n".into(),
            "/dev/fd/3".into(),
        ];
        match self.capture(&check, &path).await {
            Ok((exit, out, err)) if exit.code != Some(0) => {
                let mut st = self.lock();
                for (stream, data) in [(Stream::Stdout, out), (Stream::Stderr, err)] {
                    self.output(&mut st, &id, stream, data);
                }
                if let Some(j) = st.jobs.get_mut(&id) {
                    j.exit = Some(exit);
                }
                self.top_exit(&mut st, &id, true);
                return;
            }
            Ok(_) => {}
            Err(e) => {
                self.fail_before_run(&id, format!("agent init: 无法运行 Bash：{e}\n"));
                return;
            }
        }
        let argv = vec![
            bash,
            "--noprofile".into(),
            "--norc".into(),
            "/dev/fd/3".into(),
        ];
        let ws = self.env.workspace.clone();
        if let Err(e) = self.start_run(&id, argv, ws, Some(&path)) {
            self.fail_before_run(&id, format!("agent init: 无法运行 Bash：{e}\n"));
        }
    }

    fn fail_before_run(&self, id: &str, msg: String) {
        let mut st = self.lock();
        self.output(&mut st, id, Stream::Stderr, msg.into_bytes());
        if let Some(j) = st.jobs.get_mut(id) {
            j.exit = Some(Exit {
                code: Some(127),
                signal: None,
            });
        }
        self.top_exit(&mut st, id, false);
    }

    /// 运行一个短命令并收集输出（语法检查用）。
    async fn capture(
        &self,
        argv: &[String],
        fd3: &Path,
    ) -> std::io::Result<(Exit, Vec<u8>, Vec<u8>)> {
        let (pid, out, err) = spawn(argv, &self.env.workspace, &self.env.vars, None, Some(fd3))?;
        let waiter = self.reaper.wait(pid);
        let (a, b) = tokio::join!(read_all(out), read_all(err));
        let exit = waiter.await.map_err(|_| std::io::Error::other("reaper"))?;
        Ok((exit, a, b))
    }

    /// 启动一次运行：进程组首进程，stdin 接空设备，两条输出管道。
    fn start_run(
        &self,
        id: &str,
        argv: Vec<String>,
        cwd: PathBuf,
        fd3: Option<&Path>,
    ) -> std::io::Result<()> {
        let (pid, out, err) = spawn(&argv, &cwd, &self.env.vars, Some(id), fd3)?;
        let waiter = self.reaper.wait(pid);
        let run = {
            let mut st = self.lock();
            let j = st.jobs.get_mut(id).expect("job");
            j.run += 1;
            j.pgid = Some(pid);
            j.phase = Phase::Running;
            j.open += 2;
            j.run_started = Instant::now();
            j.run
        };
        for (fd, stream) in [(out, Stream::Stdout), (err, Stream::Stderr)] {
            let this = self.clone();
            let id = id.to_string();
            tokio::spawn(async move { this.pump(id, fd, stream).await });
        }
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let exit = waiter.await.unwrap_or(Exit {
                code: None,
                signal: Some(9),
            });
            this.run_exited(id, run, argv, cwd, exit).await;
        });
        Ok(())
    }

    async fn pump(&self, id: String, fd: OwnedFd, stream: Stream) {
        let Ok(mut rx) = tokio::net::unix::pipe::Receiver::from_owned_fd(fd) else {
            self.stream_closed(&id);
            return;
        };
        let mut buf = vec![0u8; CHUNK];
        loop {
            match rx.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(k) => {
                    let mut st = self.lock();
                    self.output(&mut st, &id, stream, buf[..k].to_vec());
                }
            }
        }
        self.stream_closed(&id);
    }

    fn output(&self, st: &mut State, id: &str, stream: Stream, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        for chunk in data.chunks(CHUNK) {
            let Some(j) = st.jobs.get_mut(id) else {
                return;
            };
            let block = j.next_block;
            j.next_block += 1;
            self.push(
                st,
                id,
                |n| Msg::Output {
                    job: id.to_string(),
                    n,
                    block,
                    stream,
                },
                chunk.to_vec(),
            );
        }
    }

    fn stream_closed(&self, id: &str) {
        let mut st = self.lock();
        let Some(j) = st.jobs.get_mut(id) else {
            return;
        };
        j.open = j.open.saturating_sub(1);
        if j.open == 0 && j.phase == Phase::Exited {
            self.end(&mut st, id);
        }
    }

    async fn run_exited(&self, id: String, run: u32, argv: Vec<String>, cwd: PathBuf, exit: Exit) {
        // 补读：等管道关闭，最多 50 毫秒。
        let deadline = Instant::now() + DRAIN;
        while Instant::now() < deadline {
            if self.lock().jobs.get(&id).is_none_or(|j| j.open == 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut st = self.lock();
        let Some(j) = st.jobs.get_mut(&id) else {
            return;
        };
        j.exit = Some(exit);
        j.pgid = None;
        if j.restart && !j.stopping {
            j.phase = Phase::Backoff;
            if j.run_started.elapsed() >= BACKOFF_RESET {
                j.backoff = BACKOFF_MIN;
            }
            let delay = j.backoff;
            j.backoff = (j.backoff * 2).min(BACKOFF_MAX);
            let code = exit.code;
            let signal = exit.signal_name();
            self.push(
                &mut st,
                &id,
                |n| Msg::RunExit {
                    job: id.clone(),
                    n,
                    run,
                    exit: code,
                    signal,
                },
                Vec::new(),
            );
            drop(st);
            let this = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                // 重启前核对期望状态：取消后不再拉起（A24）。
                let go = this
                    .lock()
                    .jobs
                    .get(&id)
                    .is_some_and(|j| j.phase == Phase::Backoff && !j.stopping);
                if go && let Err(e) = this.start_run(&id, argv, cwd, None) {
                    let mut st = this.lock();
                    this.output(
                        &mut st,
                        &id,
                        Stream::Stderr,
                        format!("agent init: 无法重启：{e}\n").into_bytes(),
                    );
                    this.top_exit(&mut st, &id, false);
                }
            });
            return;
        }
        self.top_exit(&mut st, &id, false);
    }

    /// 顶层退出：以当时最后一块的序号作为观察游标。
    fn top_exit(&self, st: &mut State, id: &str, syntax: bool) {
        let Some(j) = st.jobs.get_mut(id) else {
            return;
        };
        if matches!(j.phase, Phase::Exited | Phase::Done) {
            return;
        }
        j.phase = Phase::Exited;
        j.pgid = None;
        let cursor = j.next_block - 1;
        let exit = j.exit.unwrap_or(Exit {
            code: None,
            signal: None,
        });
        let open = j.open;
        if j.kind == Kind::Boot {
            st.boot = BootState::Exited {
                job: id.to_string(),
                exit: exit.code,
                signal: exit.signal_name(),
            };
        }
        self.push(
            st,
            id,
            |n| Msg::TopExit {
                job: id.to_string(),
                n,
                exit: exit.code,
                signal: exit.signal_name(),
                cursor,
                syntax,
            },
            Vec::new(),
        );
        if open == 0 {
            self.end(st, id);
        }
        let _ = std::fs::remove_file(self.env.scripts.join(id));
    }

    fn end(&self, st: &mut State, id: &str) {
        let Some(j) = st.jobs.get_mut(id) else {
            return;
        };
        if j.phase == Phase::Done {
            return;
        }
        j.phase = Phase::Done;
        let final_block = j.next_block - 1;
        self.push(
            st,
            id,
            |n| Msg::JobEnd {
                job: id.to_string(),
                n,
                final_block,
            },
            Vec::new(),
        );
    }

    /// 取消作业：先置为停止、撤销重启，再停止进程组。重复取消返回当前状态。
    pub fn cancel(&self, id: &str) -> Option<JobInfo> {
        let mut st = self.lock();
        let j = st.jobs.get_mut(id)?;
        j.stopping = true;
        match (j.phase, j.pgid) {
            (Phase::Backoff, _) => {
                self.top_exit(&mut st, id, false);
            }
            (Phase::Running, Some(pg)) => {
                kill_group(pg, rustix::process::Signal::TERM);
                tokio::spawn(async move {
                    tokio::time::sleep(KILL_GRACE).await;
                    kill_group(pg, rustix::process::Signal::KILL);
                });
            }
            _ => {}
        }
        st.jobs.get(id).map(Job::info)
    }

    /// 停止所有作业（init 收到 `SIGTERM`），等它们退出，最多等 `KILL_GRACE` 再强杀。
    pub async fn stop_all(&self) {
        let ids: Vec<String> = self.lock().jobs.keys().cloned().collect();
        for id in &ids {
            self.cancel(id);
        }
        let deadline = Instant::now() + KILL_GRACE + Duration::from_secs(1);
        while Instant::now() < deadline {
            let running = self.lock().jobs.values().any(|j| j.phase == Phase::Running);
            if !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn kill_group(pg: i32, sig: rustix::process::Signal) {
    if let Some(pid) = rustix::process::Pid::from_raw(pg) {
        let _ = rustix::process::kill_process_group(pid, sig);
    }
}

async fn read_all(fd: OwnedFd) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(mut rx) = tokio::net::unix::pipe::Receiver::from_owned_fd(fd) {
        let _ = rx.read_to_end(&mut out).await;
    }
    out
}

/// fork/exec 一个进程：新会话、stdin 接空设备、两条管道、固定环境。`fd3` 以只读
/// 方式重新打开后作为描述符 3。返回进程号和两条管道的读端。
fn spawn(
    argv: &[String],
    cwd: &Path,
    vars: &[(String, String)],
    job: Option<&str>,
    fd3: Option<&Path>,
) -> std::io::Result<(i32, OwnedFd, OwnedFd)> {
    use std::os::unix::process::CommandExt;
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("缺少程序"))?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(j) = job {
        cmd.env("AGENT_JOB", j);
    }
    let file = match fd3 {
        Some(p) => Some(std::fs::File::open(p)?),
        None => None,
    };
    let raw3 = file.as_ref().map(|f| {
        use std::os::fd::AsRawFd;
        f.as_raw_fd()
    });
    // SAFETY: 子进程里只调用 setsid 和 dup2 两个异步信号安全的系统调用。
    unsafe {
        cmd.pre_exec(move || {
            rustix::process::setsid()?;
            if let Some(src) = raw3 {
                use std::os::fd::{BorrowedFd, FromRawFd};
                let fd = BorrowedFd::borrow_raw(src);
                if src == 3 {
                    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
                } else {
                    let mut dst = OwnedFd::from_raw_fd(3);
                    let r = rustix::io::dup2(fd, &mut dst);
                    std::mem::forget(dst);
                    r?;
                }
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    let out: OwnedFd = child.stdout.take().expect("stdout").into();
    let err: OwnedFd = child.stderr.take().expect("stderr").into();
    drop(file);
    // 不调用 wait：由 init 的收尸循环回收。
    drop(child);
    Ok((pid, out, err))
}

fn first_line(script: &[u8]) -> String {
    let s = String::from_utf8_lossy(script);
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        out.push('…');
    }
    out
}

/// argv 的可读形式：需要时加单引号。
pub fn shell_words(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(
            shell_words(&["echo".into(), "a b".into(), "it's".into()]),
            "echo 'a b' 'it'\\''s'"
        );
        assert_eq!(first_line(b"\n  # hi\nx\n"), "# hi");
    }
}
