//! 作业表：宿主派发的脚本、进程组、输出块、未确认事件的暂存与重发。
//!
//! 所有状态在一把短锁里。读输出、等子进程退出都是单独的任务，
//! 拿到结果后加锁更新状态，再唤醒发送任务。顶层 Bash 退出即作业结束，
//! 之后仍持有管道的后台进程的输出只排空，不保存（01）。

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

#[derive(Clone, Copy)]
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
}

impl From<std::process::ExitStatus> for Exit {
    fn from(s: std::process::ExitStatus) -> Self {
        Self {
            code: s.code(),
            signal: s.signal(),
        }
    }
}
impl Exit {
    fn signal_name(&self) -> Option<String> {
        self.signal.map(super::signal_name)
    }
}
use crate::protocol::{CHUNK, Frame, JobInfo, Msg, Stream};

/// 未确认输出的总上限。
pub const SPOOL_LIMIT: usize = 16 << 20;
/// 未确认终态的作业数上限，超过后拒绝新作业。
pub const UNACKED_LIMIT: usize = 1024;
/// 顶层进程退出后对管道的补读时间。
const DRAIN: Duration = Duration::from_millis(50);
/// 取消与停止时 `SIGTERM` 到 `SIGKILL` 的间隔。
pub const KILL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 进程在运行（或正在做语法检查）。
    Running,
    /// 顶层 Bash 已退出，作业结束。管道可能仍有写端，只排空。
    Exited,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Running => "running",
            Phase::Exited => "exited",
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
    pub command: String,
    digest: [u8; 32],
    phase: Phase,
    /// 进程组号。顶层退出且两条管道都关闭后清空，之后不再向这个号发信号：
    /// 组已经没有可见的成员，号可能被复用。
    pgid: Option<i32>,
    exit: Option<Exit>,
    /// 当前打开的输出管道数。
    open: u32,
    next_block: u64,
    next_n: u64,
    acked: u64,
    events: VecDeque<Event>,
}

impl Job {
    fn info(&self) -> JobInfo {
        JobInfo {
            job: self.id.clone(),
            command: self.command.clone(),
            state: self.phase.as_str().into(),
            exit: self.exit.and_then(|e| e.code),
            signal: self.exit.and_then(|e| e.signal_name()),
            next_block: self.next_block,
        }
    }

    fn terminal_unacked(&self) -> bool {
        self.phase == Phase::Exited && !self.events.is_empty()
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
    pub env: Arc<Env>,
}

impl Jobs {
    pub fn new(env: Env) -> Self {
        Self {
            st: Arc::new(Mutex::new(State {
                jobs: BTreeMap::new(),
                spool: 0,
                order: 0,
                queue: VecDeque::new(),
                sent: BTreeMap::new(),
            })),
            notify: Arc::new(Notify::new()),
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

    /// 本代的作业，按作业号的数字从小到大。
    pub fn list(&self) -> Vec<JobInfo> {
        let mut v: Vec<JobInfo> = self.lock().jobs.values().map(Job::info).collect();
        v.sort_by_key(|j| (j.job.len(), j.job.clone()));
        v
    }

    fn unacked_terminal(st: &State) -> usize {
        st.jobs.values().filter(|j| j.terminal_unacked()).count()
    }

    // ---- 作业 ----

    /// 宿主派发的脚本。同一作业号、同一内容返回已知状态，内容不同报冲突。
    /// 一代只有一个 daemon，作业记录在本代内不删除，所以宿主可以按原作业号补发
    /// daemon 不认识的脚本。返回 `Err` 为不接收的原因。
    pub fn dispatch(&self, id: &str, script: Vec<u8>) -> Result<JobInfo, String> {
        let digest: [u8; 32] = Sha256::digest(&script).into();
        let mut st = self.lock();
        if let Some(j) = st.jobs.get(id) {
            if j.digest == digest {
                return Ok(j.info());
            }
            return Err("conflict".into());
        }
        if Self::unacked_terminal(&st) >= UNACKED_LIMIT {
            return Err("busy".into());
        }
        st.jobs.insert(
            id.to_string(),
            Job {
                id: id.to_string(),
                command: first_line(&script),
                digest,
                phase: Phase::Running,
                pgid: None,
                exit: None,
                open: 0,
                next_block: 1,
                next_n: 0,
                acked: 0,
                events: VecDeque::new(),
            },
        );
        let info = st.jobs[id].info();
        drop(st);
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move { this.run_script(id, script).await });
        Ok(info)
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
            self.fail_before_run(&id, format!("agent daemon: 无法保存脚本：{e}\n"));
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
                self.fail_before_run(&id, format!("agent daemon: 无法运行 Bash：{e}\n"));
                return;
            }
        }
        let argv = vec![
            bash,
            "--noprofile".into(),
            "--norc".into(),
            "/dev/fd/3".into(),
        ];
        if let Err(e) = self.start_run(&id, argv, &path) {
            self.fail_before_run(&id, format!("agent daemon: 无法运行 Bash：{e}\n"));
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
        let output = spawn(argv, &self.env.workspace, &self.env.vars, None, Some(fd3))?
            .wait_with_output()
            .await?;
        Ok((output.status.into(), output.stdout, output.stderr))
    }

    /// 启动一次运行：进程组首进程，stdin 接空设备，两条输出管道。
    fn start_run(&self, id: &str, argv: Vec<String>, fd3: &Path) -> std::io::Result<()> {
        let mut child = spawn(
            &argv,
            &self.env.workspace,
            &self.env.vars,
            Some(id),
            Some(fd3),
        )?;
        let pid = child.id().expect("just spawned") as i32;
        {
            let mut st = self.lock();
            let j = st.jobs.get_mut(id).expect("job");
            j.pgid = Some(pid);
            j.open = 2;
        }
        // 顶层进程退出与两条管道 EOF 分开处理，后台后代由 systemd 收养。顶层退出后
        // 读任务继续排空管道，后台程序不会因写入失败而退出。
        tokio::spawn(
            self.clone()
                .pump(id.into(), child.stdout.take().unwrap(), Stream::Stdout),
        );
        tokio::spawn(
            self.clone()
                .pump(id.into(), child.stderr.take().unwrap(), Stream::Stderr),
        );
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let exit = child.wait().await.map(Exit::from).unwrap_or(Exit {
                code: None,
                signal: None,
            });
            this.run_exited(id, exit).await;
        });
        Ok(())
    }

    async fn pump(self, id: String, mut rx: impl tokio::io::AsyncRead + Unpin, stream: Stream) {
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

    /// 记录一段输出。顶层退出后的输出不保存。
    fn output(&self, st: &mut State, id: &str, stream: Stream, data: Vec<u8>) {
        if data.is_empty() || st.jobs.get(id).is_none_or(|j| j.phase != Phase::Running) {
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
            j.pgid = None;
        }
    }

    async fn run_exited(&self, id: String, exit: Exit) {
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
        self.top_exit(&mut st, &id, false);
    }

    /// 顶层退出：以当时最后一块的序号作为观察游标，作业到此结束。
    fn top_exit(&self, st: &mut State, id: &str, syntax: bool) {
        let Some(j) = st.jobs.get_mut(id) else {
            return;
        };
        if j.phase == Phase::Exited {
            return;
        }
        j.phase = Phase::Exited;
        let late = j.open > 0;
        if !late {
            j.pgid = None;
        }
        let cursor = j.next_block - 1;
        let exit = j.exit.unwrap_or(Exit {
            code: None,
            signal: None,
        });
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
                late,
            },
            Vec::new(),
        );
        let _ = std::fs::remove_file(self.env.scripts.join(id));
    }

    /// 取消作业：向进程组发 `SIGTERM`，宽限期后组内仍有进程就发 `SIGKILL`。
    /// 顶层 Bash 先退出不影响补发：忽略 TERM 的后台子进程同样被杀掉。
    /// 作业已经结束时，再按环境变量 `AGENT_JOB` 找它留下的进程：用 `setsid` 启动的不在进程组里；
    /// 输出管道都关闭后，进程组号可能已被别人用上，也不能再用。
    pub fn cancel(&self, id: &str) -> Option<JobInfo> {
        let st = self.lock();
        let j = st.jobs.get(id)?;
        if let Some(pg) = j.pgid {
            kill_group(pg, rustix::process::Signal::TERM);
            tokio::spawn(async move {
                tokio::time::sleep(KILL_GRACE).await;
                if group_alive(pg) {
                    kill_group(pg, rustix::process::Signal::KILL);
                }
            });
        }
        if j.phase == Phase::Exited {
            let left = Left::of(id, &self.env.vars);
            if left.kill(rustix::process::Signal::TERM) {
                tokio::spawn(async move {
                    tokio::time::sleep(KILL_GRACE).await;
                    left.kill(rustix::process::Signal::KILL);
                });
            }
        }
        Some(j.info())
    }

    /// 停止所有作业（daemon 收到 `SIGTERM`），等它们退出，最多等 `KILL_GRACE` 再强杀。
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

/// 作业留下的进程：环境变量 `AGENT_JOB` 是这个作业，运行目录也是本 daemon 的。
/// 进程驱动的几个实例与宿主共用进程空间，作业号会重复，只看作业号会停掉别人的程序。
struct Left {
    job: String,
    run_dir: Option<String>,
}

impl Left {
    fn of(job: &str, vars: &[(String, String)]) -> Self {
        let dir = vars.iter().find(|(k, _)| k == super::RUN_DIR_ENV);
        Self {
            job: job.to_string(),
            run_dir: dir.map(|(_, v)| v.clone()),
        }
    }

    fn owns(&self, environ: &[u8]) -> bool {
        let get = |name: &str| {
            environ.split(|b| *b == 0).find_map(|v| {
                v.strip_prefix(name.as_bytes())
                    .and_then(|v| v.strip_prefix(b"="))
            })
        };
        get("AGENT_JOB") == Some(self.job.as_bytes())
            && get(super::RUN_DIR_ENV) == self.run_dir.as_deref().map(str::as_bytes)
    }

    /// 发信号，返回是否找到。
    fn kill(&self, sig: rustix::process::Signal) -> bool {
        let mut found = false;
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
                continue;
            };
            let Ok(env) = std::fs::read(e.path().join("environ")) else {
                continue;
            };
            if self.owns(&env)
                && let Some(p) = rustix::process::Pid::from_raw(pid)
            {
                found |= rustix::process::kill_process(p, sig).is_ok();
            }
        }
        found
    }
}

/// 进程组里是否还有进程（`kill(-pg, 0)`）。
fn group_alive(pg: i32) -> bool {
    rustix::process::Pid::from_raw(pg)
        .is_some_and(|pid| rustix::process::test_kill_process_group(pid).is_ok())
}

/// fork/exec 一个进程：新会话、stdin 接空设备、两条管道、固定环境。`fd3` 以只读
/// 方式重新打开后作为描述符 3。由调用方等待直接子进程。
fn spawn(
    argv: &[String],
    cwd: &Path,
    vars: &[(String, String)],
    job: Option<&str>,
    fd3: Option<&Path>,
) -> std::io::Result<Child> {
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
    cmd.spawn()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        assert_eq!(first_line(b"\n  # hi\nx\n"), "# hi");
    }

    /// `Z` 是退出后等待回收，`X` 是正在回收。
    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with(['Z', 'X']),
            Err(_) => false,
        }
    }

    /// 同一进程空间里另一个实例的同号作业不算自己的。
    #[test]
    fn leftovers_belong_to_this_daemon() {
        let dir = |d: &str| vec![(super::super::RUN_DIR_ENV.to_string(), d.to_string())];
        let env = b"PATH=/bin\0AGENT_JOB=j1\0AGENT_OS_RUN_DIR=/tmp/a\0";
        assert!(Left::of("j1", &dir("/tmp/a")).owns(env));
        assert!(!Left::of("j1", &dir("/tmp/b")).owns(env));
        assert!(!Left::of("j1", &[]).owns(env));
        assert!(!Left::of("j", &dir("/tmp/a")).owns(env));
        assert!(Left::of("j1", &[]).owns(b"AGENT_JOB=j1\0"));
        assert!(!Left::of("j1", &dir("/tmp/a")).owns(b"AGENT_JOB=j1\0"));
    }

    /// 作业结束后留下的后台程序把输出重定向走了，仍能按作业号停掉；别的作业不受影响。
    /// a 另有一个程序占着输出管道，这时进程组还在用，不在组里的也要停。
    #[tokio::test]
    async fn cancel_finds_redirected_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let jobs = Jobs::new(Env {
            workspace: dir.path().to_path_buf(),
            bash: "/bin/bash".into(),
            scripts,
            vars: vec![("PATH".into(), "/usr/bin:/bin".into())],
        });
        // 作业号写得特别，免得碰到同时运行的其他测试。
        let me = std::process::id();
        let (a, b) = (format!("jt{me}a"), format!("jt{me}b"));
        for (id, f, more) in [(&a, "a", "sleep 60 &\n"), (&b, "b", "")] {
            let s = format!("{more}setsid sleep 60 > log 2>&1 &\necho $! > {f}\n");
            jobs.dispatch(id, s.into_bytes()).unwrap();
        }
        let ended = |id: &str| jobs.info(id).is_some_and(|j| j.state == "exited");
        for _ in 0..200 {
            if ended(&a) && ended(&b) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = |f: &str| -> i32 {
            let s = std::fs::read_to_string(dir.path().join(f)).unwrap();
            s.trim().parse().unwrap()
        };
        assert!(alive(pid("a")) && alive(pid("b")));
        for (id, f) in [(&a, "a"), (&b, "b")] {
            assert!(alive(pid("b")));
            jobs.cancel(id).unwrap();
            for _ in 0..100 {
                if !alive(pid(f)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!alive(pid(f)), "{f}");
        }
    }

    /// 03：顶层 Bash 先退出，组内忽略 TERM 的后台进程仍被宽限期后的 KILL 结束；
    /// 它持有输出管道，所以 `top_exit` 带 `late`。
    #[tokio::test]
    async fn cancel_kills_group_after_top_exit() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let jobs = Jobs::new(Env {
            workspace: dir.path().to_path_buf(),
            bash: "/bin/bash".into(),
            scripts,
            vars: vec![("PATH".into(), "/usr/bin:/bin".into())],
        });
        let script = b"(trap '' TERM; exec sleep 60) &\necho $! > child\nexit 3\n".to_vec();
        jobs.dispatch("j1", script).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while jobs.info("j1").unwrap().state != "exited" {
            assert!(Instant::now() < deadline, "top exit not seen");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(jobs.info("j1").unwrap().exit, Some(3));
        let late = jobs.lock().jobs["j1"]
            .events
            .iter()
            .any(|e| matches!(e.frame.msg, Msg::TopExit { late: true, .. }));
        assert!(late);
        let pid: i32 = std::fs::read_to_string(dir.path().join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(alive(pid));
        jobs.cancel("j1").unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(alive(pid), "TERM is ignored");
        let deadline = Instant::now() + KILL_GRACE + Duration::from_secs(3);
        while alive(pid) {
            assert!(Instant::now() < deadline, "child survived cancel");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
