//! `agent daemon`：由 systemd 管理的实例服务。监听 bridge 与 CLI 两个 socket，执行宿主派发的
//! 脚本，收尸，收到 `SIGTERM` 后停止所有作业并退出。unit 不自动重启，daemon 退出即关机，
//! 所以一代只有一个 daemon（03）。

use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::jobs::{Env, Jobs};
use crate::protocol::{
    self, EXIT_UNAVAILABLE, EXIT_UNKNOWN, Frame, Msg, Stream, read_frame, write_frame,
};

/// 宿主连接上写入无进展的上限。
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// 默认的 PATH。
pub const DEFAULT_PATH: &str =
    "/opt/agent-os/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone)]
pub struct DaemonArgs {
    pub instance: String,
    pub epoch: i64,
    pub run_dir: PathBuf,
    pub workspace: PathBuf,
    pub bash: PathBuf,
    pub path: String,
}

impl DaemonArgs {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut a = DaemonArgs {
            instance: String::new(),
            epoch: -1,
            run_dir: PathBuf::from(super::RUN_DIR),
            workspace: PathBuf::from("/workspace"),
            bash: PathBuf::from("/opt/agent-os/bin/bash"),
            path: DEFAULT_PATH.into(),
        };
        let mut it = args.iter();
        while let Some(k) = it.next() {
            let mut val = || it.next().cloned().ok_or(format!("{k} 缺少参数"));
            match k.as_str() {
                "--instance" => a.instance = val()?,
                // 虚拟机里 unit 的环境变量为空，参数也为空，下面改从内核命令行读（25）。
                "--epoch" => {
                    let v = val()?;
                    if !v.is_empty() {
                        a.epoch = v.parse().map_err(|_| "--epoch 无效")?;
                    }
                }
                "--run-dir" => a.run_dir = val()?.into(),
                "--workspace" => a.workspace = val()?.into(),
                "--bash" => a.bash = val()?.into(),
                "--path" => a.path = val()?,
                other => return Err(format!("未知参数 {other}")),
            }
        }
        if a.instance.is_empty() || a.epoch < 0 {
            let (i, e) = super::vsock::from_cmdline(
                &std::fs::read_to_string("/proc/cmdline").unwrap_or_default(),
            );
            if a.instance.is_empty() {
                a.instance = i.unwrap_or_default();
            }
            if a.epoch < 0 {
                a.epoch = e.unwrap_or(-1);
            }
        }
        if a.instance.is_empty() || a.epoch < 0 {
            return Err("需要 --instance 和 --epoch".into());
        }
        Ok(a)
    }
}

pub fn main(args: &[String]) -> i32 {
    let args = match DaemonArgs::parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("agent daemon: {e}");
            return 2;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("agent daemon: {e}");
            return 1;
        }
    };
    let code = match rt.block_on(run(args)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("agent daemon: {e}");
            1
        }
    };
    // 写 U 盘的线程可能还没结束，不等它。
    rt.shutdown_background();
    code
}

struct HostConn {
    id: u64,
    ctrl: mpsc::Sender<Frame>,
    tasks: Vec<JoinHandle<()>>,
}

struct Daemon {
    args: DaemonArgs,
    jobs: Jobs,
    host: Mutex<Option<HostConn>>,
    next_conn: AtomicU64,
    next_req: AtomicU64,
    calls: Mutex<HashMap<u64, oneshot::Sender<Frame>>>,
}

pub async fn run(args: DaemonArgs) -> std::io::Result<()> {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&args.run_dir)?;
    std::fs::set_permissions(&args.run_dir, std::fs::Permissions::from_mode(0o700))?;
    let scripts = args.run_dir.join("scripts");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&scripts)?;
    let bridge = listen(&args.run_dir.join("bridge.sock"))?;
    let cli = listen(&args.run_dir.join("cli.sock"))?;
    // 虚拟机里经 vsock 接宿主（25）：内核命令行带实例 ID 且有 /dev/vsock 才监听，宿主上
    // 的进程驱动和容器都不会满足。端口被占用时出错退出，unit 随即关机。
    let in_vm =
        super::vsock::from_cmdline(&std::fs::read_to_string("/proc/cmdline").unwrap_or_default())
            .0
            .is_some();
    let vsock = if in_vm && Path::new("/dev/vsock").exists() {
        Some((
            super::vsock::VsockListener::bind(super::vsock::PORT_BRIDGE)?,
            super::vsock::VsockListener::bind(super::vsock::PORT_EXEC)?,
            super::vsock::VsockListener::bind(super::vsock::PORT_HARDWARE)?,
        ))
    } else {
        None
    };

    let mut vars = vec![
        ("PATH".to_string(), args.path.clone()),
        ("HOME".into(), "/root".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("TERM".into(), "dumb".into()),
        ("USER".into(), "root".into()),
    ];
    if args.run_dir != Path::new(super::RUN_DIR) {
        vars.push((
            super::RUN_DIR_ENV.into(),
            args.run_dir.display().to_string(),
        ));
    }
    let env = Env {
        workspace: args.workspace.clone(),
        bash: args.bash.clone(),
        scripts,
        vars,
    };
    let jobs = Jobs::new(env);
    let daemon = Arc::new(Daemon {
        args,
        jobs,
        host: Mutex::new(None),
        next_conn: AtomicU64::new(0),
        next_req: AtomicU64::new(0),
        calls: Mutex::new(HashMap::new()),
    });

    let i = daemon.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((s, _)) = bridge.accept().await {
                if !super::peer_allowed(&s) {
                    continue;
                }
                let i = i.clone();
                tokio::spawn(async move { i.bridge_conn(s).await });
            }
        }
    });
    let in_vm = vsock.is_some();
    if let Some((vb, ve, vh)) = vsock {
        // 硬件通道（24）。
        tokio::spawn(async move {
            loop {
                if let Ok((s, cid)) = vh.accept().await {
                    if !super::vsock::peer_allowed(cid) {
                        continue;
                    }
                    tokio::spawn(async move {
                        if let Err(e) = super::vsock::serve_hardware(s).await {
                            eprintln!("agent daemon: 硬件通道：{e}");
                        }
                    });
                }
            }
        });
        let run_dir = daemon.args.run_dir.clone();
        tokio::spawn(async move {
            loop {
                if let Ok((s, cid)) = vb.accept().await {
                    if !super::vsock::peer_allowed(cid) {
                        continue;
                    }
                    let d = run_dir.clone();
                    tokio::spawn(async move {
                        let _ = super::vsock::serve_bridge(s, d).await;
                    });
                }
            }
        });
        let (cwd, vars) = (daemon.args.workspace.clone(), vars_for_exec(&daemon.args));
        tokio::spawn(async move {
            loop {
                if let Ok((s, cid)) = ve.accept().await {
                    if !super::vsock::peer_allowed(cid) {
                        continue;
                    }
                    let (cwd, vars) = (cwd.clone(), vars.clone());
                    tokio::spawn(async move {
                        let _ = super::vsock::serve_exec(s, &cwd, &vars).await;
                    });
                }
            }
        });
    }
    let i = daemon.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((s, _)) = cli.accept().await {
                if !super::peer_allowed(&s) {
                    continue;
                }
                let i = i.clone();
                tokio::spawn(async move { i.cli_conn(s).await });
            }
        }
    });

    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    daemon.jobs.stop_all().await;
    // 虚拟机里 USB 设备的数据由本进程搬运，退出以后就断开了，之后系统再卸载 U 盘已经写不进去。
    // 容器的 `/sys/block` 是宿主的，U 盘也由宿主写完。
    if in_vm && crate::hardware::storage::present(Path::new("/sys")) {
        let sync = tokio::task::spawn_blocking(rustix::fs::sync);
        if tokio::time::timeout(SYNC_ON_EXIT, sync).await.is_err() {
            eprintln!(
                "agent daemon: U 盘没有在 {} 秒内写完",
                SYNC_ON_EXIT.as_secs()
            );
        }
    }
    Ok(())
}

/// 退出前等 U 盘写完的时间，比 `agent.service` 的 `TimeoutStopSec` 短。
const SYNC_ON_EXIT: Duration = Duration::from_secs(75);

/// 执行通道的环境变量：与作业相同的固定变量（25）。
fn vars_for_exec(a: &DaemonArgs) -> Vec<(String, String)> {
    vec![
        ("PATH".to_string(), a.path.clone()),
        ("HOME".into(), "/root".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("TERM".into(), "dumb".into()),
        ("USER".into(), "root".into()),
    ]
}

fn listen(path: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// `agent job list` 默认列出的已结束作业数。
const RECENT_JOBS: usize = 20;

impl Daemon {
    /// 控制帧不能悄悄丢掉：队列满了就断开，由宿主重连后重新核对（03）。
    fn send_ctrl(&self, f: Frame) -> bool {
        let (sent, id) = {
            let g = self.host.lock().unwrap_or_else(|e| e.into_inner());
            match g.as_ref() {
                Some(h) => (h.ctrl.try_send(f), h.id),
                None => return false,
            }
        };
        match sent {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.drop_conn(id);
                false
            }
        }
    }

    // ---- 宿主连接 ----

    async fn bridge_conn(self: Arc<Self>, stream: UnixStream) {
        let (mut rd, mut wr) = stream.into_split();
        let hello = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut rd)).await;
        let Ok(Ok(Some(Frame {
            msg:
                Msg::Hello {
                    instance,
                    epoch,
                    min,
                    max,
                    ..
                },
            ..
        }))) = hello
        else {
            return;
        };
        let reply = if instance != self.args.instance || epoch != self.args.epoch {
            Msg::HelloErr {
                reason: format!(
                    "实例或代次不符：本机为 {} 第 {} 代",
                    self.args.instance, self.args.epoch
                ),
                min: protocol::VERSION_MIN,
                max: protocol::VERSION_MAX,
            }
        } else if let Some(v) = protocol::negotiate(min, max) {
            Msg::HelloOk {
                version: v,
                epoch: self.args.epoch,
            }
        } else {
            Msg::HelloErr {
                reason: "没有共同的协议版本".into(),
                min: protocol::VERSION_MIN,
                max: protocol::VERSION_MAX,
            }
        };
        let ok = matches!(reply, Msg::HelloOk { .. });
        if write_frame(&mut wr, &Frame::new(reply)).await.is_err() || !ok {
            return;
        }
        let id = self.next_conn.fetch_add(1, Ordering::SeqCst) + 1;
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Frame>(1024);
        // 写任务：优先发控制帧，每发一个数据帧就重新检查控制队列。
        let jobs = self.jobs.clone();
        let this = self.clone();
        let writer = tokio::spawn(async move {
            loop {
                let f = if let Ok(f) = ctrl_rx.try_recv() {
                    Some(f)
                } else if let Some(f) = jobs.next_event() {
                    Some(f)
                } else {
                    tokio::select! {
                        f = ctrl_rx.recv() => match f { Some(f) => Some(f), None => break },
                        _ = jobs.notify.notified() => None,
                    }
                };
                let Some(f) = f else { continue };
                match tokio::time::timeout(WRITE_TIMEOUT, write_frame(&mut wr, &f)).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
            this.drop_conn(id);
        });
        let this = self.clone();
        let reader = tokio::spawn(async move {
            while let Ok(Some(f)) = read_frame(&mut rd).await {
                this.host_frame(f);
            }
            this.drop_conn(id);
        });
        let old = self
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(HostConn {
                id,
                ctrl: ctrl_tx,
                tasks: vec![writer, reader],
            });
        if let Some(old) = old {
            for t in old.tasks {
                t.abort();
            }
        }
        self.jobs.reset_queue();
    }

    /// 连接关闭：等待中的 CLI 调用得到“结果未知”。
    fn drop_conn(&self, id: u64) {
        let mut g = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|h| h.id == id) {
            let h = g.take().expect("conn");
            drop(g);
            self.calls.lock().unwrap_or_else(|e| e.into_inner()).clear();
            for t in h.tasks {
                t.abort();
            }
        }
    }

    fn host_frame(&self, f: Frame) {
        match f.msg {
            Msg::Dispatch {
                req, job, epoch, ..
            } => {
                let (error, info) = if epoch != self.args.epoch {
                    (Some("epoch".to_string()), None)
                } else {
                    match self.jobs.dispatch(&job, f.payload) {
                        Ok(info) => (None, Some(info)),
                        Err(e) => (Some(e), self.jobs.info(&job)),
                    }
                };
                self.send_ctrl(Frame::new(Msg::Dispatched {
                    req,
                    job,
                    error,
                    info,
                }));
            }
            Msg::Cancel { req, job } => {
                let info = self.jobs.cancel(&job);
                self.send_ctrl(Frame::new(Msg::JobState { req, info }));
            }
            Msg::Query { req, job } => {
                let info = self.jobs.info(&job);
                self.send_ctrl(Frame::new(Msg::JobState { req, info }));
            }
            Msg::Ack { job, n } => self.jobs.ack(&job, n),
            Msg::CallResult { req, .. } => {
                let tx = self
                    .calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req);
                if let Some(tx) = tx {
                    let _ = tx.send(f);
                }
            }
            Msg::Ping { n } => {
                self.send_ctrl(Frame::new(Msg::Pong { n }));
            }
            _ => {}
        }
    }

    /// 经宿主处理的 CLI 命令。
    async fn call(&self, args: Vec<String>, job: Option<String>, stdin: Vec<u8>) -> Reply {
        let req = self.next_req.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req, tx);
        if !self.send_ctrl(Frame::with(Msg::Call { req, job, args }, stdin)) {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req);
            return Reply::err(EXIT_UNAVAILABLE, "agent: 宿主暂时不可用，请求没有发出\n");
        }
        match rx.await {
            Ok(Frame {
                msg: Msg::CallResult {
                    code, stderr, meta, ..
                },
                payload,
            }) => Reply {
                code,
                stdout: payload,
                stderr,
                meta,
            },
            _ => Reply::err(EXIT_UNKNOWN, "agent: 与宿主的连接中断，结果未知\n"),
        }
    }

    // ---- CLI ----

    async fn cli_conn(self: Arc<Self>, stream: UnixStream) {
        let (mut rd, mut wr) = stream.into_split();
        let Ok(Some(Frame {
            msg: Msg::Cli { args, job },
            payload,
        })) = read_frame(&mut rd).await
        else {
            return;
        };
        let r = self.cli(args, job, payload).await;
        let (code, stderr) = (r.code, r.stderr);
        let mut f = Frame::with(Msg::CliOut { code, stderr }, r.stdout);
        if !f.fits() {
            f = Frame::new(Msg::CliOut {
                code: 1,
                stderr: "agent: 结果超过 1 MiB，没有返回。请缩小查询范围\n".into(),
            });
        }
        let _ = write_frame(&mut wr, &f).await;
    }

    async fn cli(&self, args: Vec<String>, job: Option<String>, stdin: Vec<u8>) -> Reply {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match a.as_slice() {
            // 管理实例的帮助多一行，先问宿主；宿主不可达时打印本机帮助（17）。
            [] | ["help"] | ["--help"] | ["-h"] => {
                let r = self.call(vec!["help".into()], job, Vec::new()).await;
                if r.code == 0 {
                    r
                } else {
                    Reply::out(super::cli::HELP)
                }
            }
            ["version"] | ["--version"] => Reply::out(&format!(
                "agent {} (protocol {}-{})\n",
                env!("CARGO_PKG_VERSION"),
                protocol::VERSION_MIN,
                protocol::VERSION_MAX
            )),
            ["job", "list"] | ["job", "list", "--all"] => {
                let mut out = String::new();
                let all = self.jobs.list();
                // 脚本每运行一次就是一个作业，连续运行几个月会有上万个：默认只列还在运行的和最近结束的。
                let ended = all.iter().filter(|j| j.state == "exited").count();
                let mut skip = if args.len() == 3 {
                    0
                } else {
                    ended.saturating_sub(RECENT_JOBS)
                };
                if skip > 0 {
                    out.push_str(&format!(
                        "[更早结束的 {skip} 个没有列出：agent job list --all]\n"
                    ));
                }
                for j in all {
                    if j.state == "exited" && skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    let status = match (j.state.as_str(), j.exit, &j.signal) {
                        ("exited", Some(c), _) => format!("exit {c}"),
                        ("exited", None, Some(s)) => format!("killed by {s}"),
                        (s, _, _) => s.to_string(),
                    };
                    out.push_str(&format!("{}\t{}\t{}\n", j.job, status, j.command));
                }
                Reply::out(&out)
            }
            ["job", "cancel", id] => match self.jobs.cancel(id) {
                Some(j) => Reply::out(&format!("[job {} {}]\n", j.job, j.state)),
                None => Reply::err(1, &format!("agent: 本代没有作业 {id}\n")),
            },
            ["job", "read", id] => self.job_read(id, 0).await,
            ["job", "read", id, "--after", n] => match n.parse() {
                Ok(n) => self.job_read(id, n).await,
                Err(_) => usage("agent job read ID [--after N]"),
            },
            ["job", ..] => usage("agent job list [--all]|read|cancel"),
            _ => self.call(args, job, stdin).await,
        }
    }

    /// 宿主已确认的块从宿主补读，未确认的块从本地暂存读取，按序号合并。
    async fn job_read(&self, id: &str, after: u64) -> Reply {
        let local = self.jobs.info(id);
        let remote = self
            .call(
                vec![
                    "job".into(),
                    "read".into(),
                    id.into(),
                    "--after".into(),
                    after.to_string(),
                ],
                None,
                Vec::new(),
            )
            .await;
        let mut stdout = Vec::new();
        let mut stderr = String::new();
        let mut last = after;
        let online = remote.code == 0 || remote.code == 1;
        let mut more = false;
        let mut size = 0;
        if remote.code == 0
            && let Some(meta) = &remote.meta
        {
            for b in meta["blocks"].as_array().into_iter().flatten() {
                let n = b[0].as_u64().unwrap_or(0);
                let data = b[2].as_str().unwrap_or("");
                if b[1] == "stderr" {
                    stderr.push_str(data);
                } else {
                    stdout.extend_from_slice(data.as_bytes());
                }
                last = last.max(n);
                size += protocol::json_len(&data);
            }
            more = meta["more"] == true;
            for g in meta["gaps"].as_array().into_iter().flatten() {
                stderr.push_str(&format!(
                    "[blocks {}-{} lost]\n",
                    g[0].as_u64().unwrap_or(0),
                    g[1].as_u64().unwrap_or(0)
                ));
            }
        } else if local.is_none() {
            return if online {
                Reply::err(1, &format!("agent: 没有作业 {id}\n"))
            } else {
                Reply::err(remote.code, &remote.stderr)
            };
        }
        // 宿主还有没给完的块时先不接本地的，否则中间会漏掉一段。
        let spooled = if more {
            Vec::new()
        } else {
            self.jobs.spooled(id, last)
        };
        for (n, stream, data) in spooled {
            size += protocol::json_len(&String::from_utf8_lossy(&data));
            if size > protocol::MAX_FRAME * 3 / 4 && last > after {
                more = true;
                break;
            }
            match stream {
                Stream::Stdout => stdout.extend_from_slice(&data),
                Stream::Stderr => stderr.push_str(&String::from_utf8_lossy(&data)),
            }
            last = n;
        }
        if !online {
            stderr.push_str("[宿主暂时不可用，只显示本机未确认的部分]\n");
        }
        let state = match &local {
            Some(j) => match (j.state.as_str(), j.exit, &j.signal) {
                ("running", ..) => "running".to_string(),
                (_, Some(c), _) => format!("done, exit {c}"),
                (_, None, Some(s)) => format!("done, killed by {s}"),
                _ => "done".into(),
            },
            None => remote
                .meta
                .as_ref()
                .and_then(|m| m["state"].as_str().map(str::to_string))
                .unwrap_or_default(),
        };
        // 还在运行时说明会被叫醒：只给“接着看”的命令，模型会每隔几秒就查一次。
        stderr.push_str(&if more {
            format!("[job {id} {state}，后面还有输出: agent job read {id} --after {last}]\n")
        } else if state == "running" {
            format!(
                "[job {id} running，结束时会叫醒你：没有别的事就 agent wait，不用反复查看；之后的输出: agent job read {id} --after {last}]\n"
            )
        } else {
            format!("[job {id} {state}; next: agent job read {id} --after {last}]\n")
        });
        Reply {
            code: 0,
            stdout,
            stderr,
            meta: None,
        }
    }
}

struct Reply {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
    meta: Option<serde_json::Value>,
}

impl Reply {
    fn out(s: &str) -> Self {
        Self {
            code: 0,
            stdout: s.as_bytes().to_vec(),
            stderr: String::new(),
            meta: None,
        }
    }

    fn err(code: i32, s: &str) -> Self {
        Self {
            code,
            stdout: Vec::new(),
            stderr: s.into(),
            meta: None,
        }
    }
}

fn usage(u: &str) -> Reply {
    Reply::err(2, &format!("用法：{u}\n"))
}
