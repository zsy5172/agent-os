//! daemon 的收尸：收到 `SIGCHLD` 后循环 `waitpid(-1, WNOHANG)`（rustix 的 `wait`）。等待某个子进程的
//! 调用方登记后取得结果；登记前就退出的子进程先放进待领表。孤儿直接回收。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::{WaitOptions, WaitStatus, wait};
use tokio::sync::oneshot;

/// 子进程的结束方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl Exit {
    fn from(s: WaitStatus) -> Self {
        Self {
            code: s.exit_status(),
            signal: s.terminating_signal(),
        }
    }

    pub fn signal_name(&self) -> Option<String> {
        self.signal.map(super::signal_name)
    }
}

#[derive(Default)]
struct Inner {
    waiters: HashMap<i32, oneshot::Sender<Exit>>,
    /// 未登记就退出的子进程，保留一段时间供登记时取回。
    unclaimed: HashMap<i32, (Exit, Instant)>,
}

#[derive(Clone, Default)]
pub struct Reaper {
    inner: Arc<Mutex<Inner>>,
}

impl Reaper {
    /// 开始处理 `SIGCHLD`。必须在启动第一个子进程之前调用。
    pub fn start(&self) -> std::io::Result<()> {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = sig.recv() => {}
                    _ = tick.tick() => {}
                }
                this.reap();
            }
        });
        Ok(())
    }

    fn reap(&self) {
        while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG) {
            if status.stopped() || status.continued() {
                continue;
            }
            let pid = pid.as_raw_nonzero().get();
            let exit = Exit::from(status);
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match g.waiters.remove(&pid) {
                Some(tx) => {
                    let _ = tx.send(exit);
                }
                None => {
                    g.unclaimed.insert(pid, (exit, Instant::now()));
                }
            }
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.unclaimed
            .retain(|_, (_, at)| at.elapsed() < Duration::from_secs(60));
    }

    /// 等待某个子进程退出。
    pub fn wait(&self, pid: i32) -> oneshot::Receiver<Exit> {
        let (tx, rx) = oneshot::channel();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match g.unclaimed.remove(&pid) {
            Some((exit, _)) => {
                let _ = tx.send(exit);
            }
            None => {
                g.waiters.insert(pid, tx);
            }
        }
        rx
    }
}
