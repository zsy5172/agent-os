//! 实例内程序的约定（03）：测试程序扮演宿主，经 `bridge.sock` 直接与真实的 `agent daemon`
//! 说话，不需要 Main、模型和沙箱。覆盖 A02、A12、A27、A29、A30、A32 和 A48 里属于 daemon
//! 与 CLI 的部分。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use agent_os::protocol::{
    EXIT_UNAVAILABLE, EXIT_UNKNOWN, Frame, Msg, Stream, VERSION_MAX, VERSION_MIN, read_frame,
    write_frame,
};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const LIMIT: Duration = Duration::from_secs(30);

struct Guest {
    dir: tempfile::TempDir,
    _daemon: Child,
}

impl Guest {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        let agent = env!("CARGO_BIN_EXE_agent");
        let bin = std::path::Path::new(agent).parent().unwrap();
        let daemon = Command::new(agent)
            .args(["daemon", "--instance", "i1", "--epoch", "7", "--run-dir"])
            .arg(dir.path().join("run"))
            .arg("--workspace")
            .arg(dir.path().join("ws"))
            .args(["--bash", "/bin/bash", "--path"])
            .arg(format!("{}:/usr/bin:/bin", bin.display()))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let _daemon = daemon;
        Self { dir, _daemon }
    }

    fn run(&self, name: &str) -> PathBuf {
        self.dir.path().join("run").join(name)
    }

    fn ws(&self, name: &str) -> PathBuf {
        self.dir.path().join("ws").join(name)
    }

    async fn socket(&self, name: &str) -> UnixStream {
        let from = Instant::now();
        loop {
            match UnixStream::connect(self.run(name)).await {
                Ok(s) => return s,
                Err(e) if from.elapsed() > LIMIT => panic!("{name}：{e}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }

    /// 完成握手的宿主连接。
    async fn host(&self) -> Host {
        let mut h = Host::new(self.socket("bridge.sock").await);
        let ok = h.hello(7, VERSION_MIN, VERSION_MAX).await;
        assert!(matches!(ok, Msg::HelloOk { epoch: 7, .. }), "{ok:?}");
        h
    }

    /// 在实例里执行 `agent ARGS`。
    fn cli(&self, args: &[&str], stdin: &str) -> tokio::task::JoinHandle<std::process::Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent"));
        cmd.args(args)
            .env("AGENT_OS_RUN_DIR", self.dir.path().join("run"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let stdin = stdin.to_string();
        tokio::spawn(async move {
            let mut child = cmd.spawn().unwrap();
            let mut input = child.stdin.take().unwrap();
            let _ = input.write_all(stdin.as_bytes()).await;
            drop(input);
            child.wait_with_output().await.unwrap()
        })
    }
}

struct Host {
    s: UnixStream,
    /// 等回应时收到的作业事件，留给后面的 `next`。
    kept: VecDeque<Frame>,
}

impl Host {
    fn new(s: UnixStream) -> Self {
        let kept = VecDeque::new();
        Self { s, kept }
    }

    async fn hello(&mut self, epoch: i64, min: u32, max: u32) -> Msg {
        self.send(Msg::Hello {
            instance: "i1".into(),
            epoch,
            runtime_id: "test".into(),
            conn: 1,
            min,
            max,
        })
        .await;
        self.next().await.msg
    }

    async fn send(&mut self, m: Msg) {
        write_frame(&mut self.s, &Frame::new(m)).await.unwrap();
    }

    async fn next(&mut self) -> Frame {
        match self.kept.pop_front() {
            Some(f) => f,
            None => self.read().await,
        }
    }

    /// 等派发或查询的回应，其间的作业事件留着。
    async fn reply(&mut self) -> Msg {
        loop {
            let f = self.read().await;
            if matches!(f.msg, Msg::Dispatched { .. } | Msg::JobState { .. }) {
                return f.msg;
            }
            self.kept.push_back(f);
        }
    }

    async fn read(&mut self) -> Frame {
        tokio::time::timeout(LIMIT, read_frame(&mut self.s))
            .await
            .expect("超时")
            .unwrap()
            .expect("连接已关闭")
    }

    async fn until(&mut self, mut hit: impl FnMut(&Msg) -> bool) -> (Vec<Frame>, Msg) {
        let mut seen = Vec::new();
        loop {
            let f = self.next().await;
            if hit(&f.msg) {
                return (seen, f.msg);
            }
            seen.push(f);
        }
    }

    fn dispatch_frame(job: &str, epoch: i64, script: &str) -> Frame {
        let dispatch = Msg::Dispatch {
            req: 1,
            job: job.into(),
            epoch,
            decision: 1,
        };
        Frame::with(dispatch, script.as_bytes().to_vec())
    }

    /// 派发脚本，返回拒绝原因。
    async fn dispatch(&mut self, job: &str, script: &str) -> Option<String> {
        self.dispatch_in(7, job, script).await
    }

    async fn dispatch_in(&mut self, epoch: i64, job: &str, script: &str) -> Option<String> {
        let f = Self::dispatch_frame(job, epoch, script);
        write_frame(&mut self.s, &f).await.unwrap();
        let Msg::Dispatched { error, .. } = self.reply().await else {
            unreachable!()
        };
        error
    }

    async fn state(&mut self, job: &str) -> Option<String> {
        self.send(Msg::Query {
            req: 9,
            job: job.into(),
        })
        .await;
        let Msg::JobState { info, .. } = self.reply().await else {
            unreachable!()
        };
        info.map(|i| i.state)
    }

    /// 收到 `job` 的顶层退出为止，确认收到的事件。
    async fn finish(&mut self, job: &str) -> Done {
        // 其他作业的输出不留着：有的测试里它没有尽头。
        let mut frames = Vec::new();
        let m = loop {
            let f = self.next().await;
            match &f.msg {
                Msg::TopExit { job: j, .. } if j == job => break f.msg,
                Msg::Output { job: j, .. } | Msg::Gap { job: j, .. } if j == job => frames.push(f),
                _ => {}
            }
        };
        let Msg::TopExit {
            n,
            exit,
            signal,
            cursor,
            syntax,
            late,
            ..
        } = m
        else {
            unreachable!()
        };
        self.send(Msg::Ack { job: job.into(), n }).await;
        let mut done = Done {
            exit,
            signal,
            cursor,
            syntax,
            late,
            ..Default::default()
        };
        for f in frames {
            match f.msg {
                Msg::Output { block, stream, .. } => {
                    done.blocks.push(block);
                    match stream {
                        Stream::Stdout => done.out.extend(f.payload),
                        Stream::Stderr => done.err.extend(f.payload),
                    }
                }
                Msg::Gap { from, to, .. } => done.gaps.extend(from..=to),
                _ => {}
            }
        }
        done
    }
}

#[derive(Debug, Default)]
struct Done {
    exit: Option<i32>,
    signal: Option<String>,
    cursor: u64,
    syntax: bool,
    late: bool,
    out: Vec<u8>,
    err: Vec<u8>,
    blocks: Vec<u64>,
    gaps: Vec<u64>,
}

impl Done {
    fn out(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
}

async fn wait_for(p: &std::path::Path) {
    let from = Instant::now();
    while !p.exists() {
        assert!(from.elapsed() < LIMIT, "没有等到 {}", p.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A02：脚本原文逐字节到达，stdin 是空的，两条流和退出码分开；只收到半段脚本时不执行。
#[tokio::test(flavor = "multi_thread")]
async fn a02_whole_scripts_only() {
    let g = Guest::start();
    let mut h = g.host().await;
    // 差最后一个字节就断开。
    let bytes = Host::dispatch_frame("j1", 7, "touch ran\n# 结尾\n")
        .encode()
        .unwrap();
    h.s.write_all(&bytes[..bytes.len() - 1]).await.unwrap();
    drop(h);
    let mut h = g.host().await;
    assert_eq!(h.state("j1").await, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!g.ws("ran").exists());

    let script = "cp \"$AGENT_OS_RUN_DIR/scripts/$AGENT_JOB\" got\n\
                  printf '%s\\n' \"双引号 \\\" 和 '单引号'\"\n\
                  echo '错误流' >&2\n\
                  if read -r line; then echo \"stdin=$line\"; else echo 'stdin 是空的'; fi\n\
                  cat <<'EOF'\n$HOME `id` \\ 原样\nEOF\n\
                  (exit 7)\n\n\n";
    assert_eq!(h.dispatch("j1", script).await, None);
    let d = h.finish("j1").await;
    assert_eq!(std::fs::read_to_string(g.ws("got")).unwrap(), script);
    assert_eq!(
        d.out(),
        "双引号 \" 和 '单引号'\nstdin 是空的\n$HOME `id` \\ 原样\n"
    );
    assert_eq!(String::from_utf8(d.err.clone()).unwrap(), "错误流\n");
    assert_eq!(
        (d.exit, d.signal.as_deref(), d.late),
        (Some(7), None, false)
    );
    assert_eq!(d.blocks.last(), Some(&d.cursor));

    // A06：语法错误整段不执行，未知命令返回真实的错误。
    h.dispatch("j2", "touch before\nif then\n").await;
    let d = h.finish("j2").await;
    assert!(d.syntax && d.exit == Some(2), "{d:?}");
    assert!(String::from_utf8_lossy(&d.err).contains("syntax error"));
    assert!(!g.ws("before").exists());
    h.dispatch("j3", "aos_no_such_command --flag\n").await;
    let d = h.finish("j3").await;
    assert!(!d.syntax && d.exit == Some(127), "{d:?}");
    assert!(String::from_utf8_lossy(&d.err).contains("command not found"));

    // A22：磁盘写满时，程序拿到真实的错误。
    h.dispatch("j4", "echo data > /dev/full\n").await;
    let d = h.finish("j4").await;
    assert_eq!(d.exit, Some(1));
    assert!(String::from_utf8_lossy(&d.err).contains("No space left on device"));
}

/// A12：重复、内容不同、旧代次和旧连接的请求都不会让脚本多执行一次或影响新连接。
#[tokio::test(flavor = "multi_thread")]
async fn a12_repeated_and_stale_requests() {
    let g = Guest::start();
    let mut old = g.host().await;
    let script = "echo x >> count\nwhile [ ! -e go ]; do sleep 0.05; done\n";
    assert_eq!(old.dispatch("j1", script).await, None);
    assert_eq!(old.dispatch("j1", script).await, None);
    assert_eq!(
        old.dispatch("j1", "echo y >> count\n").await.as_deref(),
        Some("conflict")
    );
    assert_eq!(
        old.dispatch_in(6, "j2", "touch stale\n").await.as_deref(),
        Some("epoch")
    );

    let mut new = g.host().await;
    assert_eq!(new.dispatch("j1", script).await, None);
    // 旧连接已被关闭，迟到的取消不起作用。
    let cancel = Frame::new(Msg::Cancel {
        req: 2,
        job: "j1".into(),
    });
    let _ = write_frame(&mut old.s, &cancel).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(new.state("j1").await.as_deref(), Some("running"));
    std::fs::write(g.ws("go"), "").unwrap();
    let d = new.finish("j1").await;
    assert_eq!((d.exit, d.signal), (Some(0), None));
    assert_eq!(std::fs::read_to_string(g.ws("count")).unwrap(), "x\n");
    assert!(!g.ws("stale").exists());

    // 代次不符或没有共同协议版本的宿主握手失败。
    for (epoch, min, max) in [
        (6, VERSION_MIN, VERSION_MAX),
        (7, VERSION_MAX + 1, VERSION_MAX + 2),
    ] {
        let mut h = Host::new(g.socket("bridge.sock").await);
        let r = h.hello(epoch, min, max).await;
        assert!(
            matches!(
                r,
                Msg::HelloErr {
                    min: VERSION_MIN,
                    max: VERSION_MAX,
                    ..
                }
            ),
            "{r:?}"
        );
    }
    // 被拒绝的握手不影响现有连接。
    assert_eq!(new.state("j1").await.as_deref(), Some("exited"));
}

/// A27：断线期间作业继续，本机仍能查询，需要宿主的命令立即说明没有发出；输出超过暂存容量时，
/// 重连后收到缺失区间、尾部和退出码。
#[tokio::test(flavor = "multi_thread")]
async fn a27_output_overflows_while_disconnected() {
    let g = Guest::start();
    let mut h = g.host().await;
    let script = "echo first\nwhile [ ! -e go ]; do sleep 0.05; done\n\
                  head -c 20000000 /dev/zero | tr '\\0' z\necho; echo last\nexit 5\n";
    h.dispatch("j1", script).await;
    let (_, m) = h.until(|m| matches!(m, Msg::Output { .. })).await;
    let Msg::Output { n, .. } = m else {
        unreachable!()
    };
    h.send(Msg::Ack {
        job: "j1".into(),
        n,
    })
    .await;
    // 确认到达之后再断开，第一块就不会重发。
    assert_eq!(h.state("j1").await.as_deref(), Some("running"));
    drop(h);

    let list = g.cli(&["job", "list"], "").await.unwrap();
    assert!(String::from_utf8_lossy(&list.stdout).contains("j1"));
    let r = g.cli(&["reply", "--to", "m1"], "正文\n").await.unwrap();
    assert_eq!(r.status.code(), Some(EXIT_UNAVAILABLE), "{r:?}");
    assert!(String::from_utf8_lossy(&r.stderr).contains("没有发出"));

    std::fs::write(g.ws("go"), "").unwrap();
    let from = Instant::now();
    loop {
        let r = g.cli(&["job", "list"], "").await.unwrap();
        if !String::from_utf8_lossy(&r.stdout).contains("running") {
            break;
        }
        assert!(from.elapsed() < LIMIT, "{r:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut h = g.host().await;
    let d = h.finish("j1").await;
    assert_eq!(d.exit, Some(5));
    assert!(!d.gaps.is_empty(), "{:?}", d.blocks.len());
    // 缺失的是最早的一段，尾部完整；区间和收到的块合起来不缺不重。
    assert!(d.gaps.iter().max() < d.blocks.iter().min());
    let all: Vec<u64> = d.gaps.iter().chain(&d.blocks).copied().collect();
    assert_eq!(all, (all[0]..=d.cursor).collect::<Vec<_>>());
    assert!(d.out.ends_with(b"zzz\nlast\n"));
    assert!(d.out.len() > 15_000_000 && d.out.len() <= 16 << 20);
    drop(h);

    // 已经确认的终态不再重发。
    let mut h = g.host().await;
    h.send(Msg::Ping { n: 1 }).await;
    let (seen, _) = h.until(|m| matches!(m, Msg::Pong { .. })).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.send(Msg::Ping { n: 2 }).await;
    let (more, _) = h.until(|m| matches!(m, Msg::Pong { .. })).await;
    assert!(seen.is_empty() && more.is_empty(), "{seen:?} {more:?}");
}

/// A29：后台子进程还拿着输出时，顶层一退出就报告；之后它写的内容不保存也不出错，没有第二次
/// 完成。对照组用 `wait`，等子进程结束。
#[tokio::test(flavor = "multi_thread")]
async fn a29_background_child_keeps_the_pipes() {
    let g = Guest::start();
    let mut h = g.host().await;
    let child = "(while [ ! -e go ]; do sleep 0.05; done\n\
                 for i in $(seq 2000); do echo \"late $i\" || exit 1; done; echo ok > done-$AGENT_JOB) &\n";
    h.dispatch("j1", &format!("echo front\n{child}exit 3\n"))
        .await;
    h.dispatch("j2", &format!("echo front\n{child}wait\n"))
        .await;
    let d = h.finish("j1").await;
    assert_eq!((d.exit, d.late), (Some(3), true));
    assert_eq!(d.out(), "front\n");
    assert_eq!(h.state("j2").await.as_deref(), Some("running"));

    std::fs::write(g.ws("go"), "").unwrap();
    let (mut seen, mut waited) = (Vec::new(), String::from("front\n"));
    let late = loop {
        let f = h.next().await;
        match &f.msg {
            Msg::TopExit { job, late, .. } if job == "j2" => break *late,
            Msg::Output { job, .. } if job == "j2" => {
                waited += &String::from_utf8_lossy(&f.payload);
            }
            _ => seen.push(f.msg),
        }
    };
    wait_for(&g.ws("done-j1")).await;
    assert!(!late && waited.ends_with("late 2000\n"));
    h.send(Msg::Ping { n: 1 }).await;
    let (more, _) = h.until(|m| matches!(m, Msg::Pong { .. })).await;
    seen.extend(more.into_iter().map(|f| f.msg));
    let again = |m: &Msg| matches!(m, Msg::Output { job, .. } | Msg::TopExit { job, .. } | Msg::Gap { job, .. } if job == "j1");
    assert!(!seen.iter().any(again), "{seen:?}");
}

/// A30：一个作业不停输出且宿主不确认时，心跳、查询、取消另一个作业和它的结果照常往来。
#[tokio::test(flavor = "multi_thread")]
async fn a30_flood_does_not_block_control() {
    let g = Guest::start();
    let mut h = g.host().await;
    h.dispatch("j1", "yes 0123456789abcdef\n").await;
    h.dispatch("j2", "sleep 300\n").await;
    // 宿主停下不读，数据积压。
    tokio::time::sleep(Duration::from_secs(1)).await;
    h.send(Msg::Ping { n: 5 }).await;
    // 控制帧优先：回应之前最多是套接字里已经排着的数据。
    let mut bytes = 0;
    loop {
        let f = h.next().await;
        if matches!(f.msg, Msg::Pong { n: 5 }) {
            break;
        }
        bytes += f.payload.len();
    }
    assert!(bytes < 4 << 20, "{bytes}");
    h.send(Msg::Cancel {
        req: 3,
        job: "j2".into(),
    })
    .await;
    let d = h.finish("j2").await;
    assert_eq!(d.signal.as_deref(), Some("SIGTERM"));
    h.send(Msg::Cancel {
        req: 4,
        job: "j1".into(),
    })
    .await;
    assert!(h.finish("j1").await.signal.is_some());
}

/// A32：控制目录和两个套接字只有本用户能打开；CLI 入口不接受宿主的派发帧；脚本拿不到控制连接。
#[tokio::test(flavor = "multi_thread")]
async fn a32_control_sockets() {
    use std::os::unix::fs::PermissionsExt;
    let g = Guest::start();
    let mut h = g.host().await;
    for (name, mode) in [("", 0o700), ("bridge.sock", 0o600), ("cli.sock", 0o600)] {
        let m = std::fs::metadata(g.run(name)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, mode, "{name}");
    }
    let mut forged = g.socket("cli.sock").await;
    let f = Host::dispatch_frame("j9", 7, "touch forged\n");
    write_frame(&mut forged, &f).await.unwrap();
    let r = tokio::time::timeout(LIMIT, read_frame(&mut forged)).await;
    let reply = r.expect("CLI 入口没有回应").ok().flatten().map(|f| f.msg);
    assert!(!matches!(reply, Some(Msg::Dispatched { .. })), "{reply:?}");
    assert_eq!(h.state("j9").await, None);
    assert!(!g.ws("forged").exists());

    h.dispatch("j1", "for f in /proc/$$/fd/*; do readlink \"$f\"; done\n")
        .await;
    let d = h.finish("j1").await;
    assert!(d.out().contains("/dev/null"), "{}", d.out());
    assert!(!d.out().contains("socket:"), "{}", d.out());
}

/// A48：请求已经发出但连接在结果之前中断时，CLI 以 76 退出，并给出重试用的键。
#[tokio::test(flavor = "multi_thread")]
async fn a48_lost_result_is_reported_as_unknown() {
    let g = Guest::start();
    let mut h = g.host().await;
    let cli = g.cli(&["reply", "--to", "m1"], "正文\n");
    let (_, call) = h.until(|m| matches!(m, Msg::Call { .. })).await;
    let Msg::Call { args, .. } = call else {
        unreachable!()
    };
    let i = args.iter().position(|a| a == "--key").expect("--key");
    let key = args[i + 1].clone();
    drop(h);
    let r = cli.await.unwrap();
    assert_eq!(r.status.code(), Some(EXIT_UNKNOWN), "{r:?}");
    let err = String::from_utf8_lossy(&r.stderr);
    assert!(err.contains(&format!("[key {key}]")), "{err}");

    // 用同一个键重试时，宿主收到的键相同，据此去重。
    let mut h = g.host().await;
    let cli = g.cli(&["reply", "--to", "m1", "--key", &key], "正文\n");
    let f = loop {
        let f = h.next().await;
        if matches!(f.msg, Msg::Call { .. }) {
            break f;
        }
    };
    let Msg::Call { req, args, .. } = f.msg else {
        unreachable!()
    };
    assert_eq!(args.iter().filter(|a| **a == key).count(), 1, "{args:?}");
    assert_eq!(f.payload, "正文\n".as_bytes());
    let result = Msg::CallResult {
        req,
        code: 0,
        stderr: String::new(),
        meta: None,
    };
    let result = Frame::with(result, b"[queued r1]\n".to_vec());
    write_frame(&mut h.s, &result).await.unwrap();
    let r = cli.await.unwrap();
    assert_eq!(
        (r.status.code(), r.stdout.as_slice()),
        (Some(0), &b"[queued r1]\n"[..])
    );
}
