//! 宿主关机或重启时，先让本机的实例正常关机。
//!
//! 沙箱不属于任何 systemd unit，因为重启服务时它们要继续运行。宿主关机的最后一步，
//! systemd 只给剩下的进程发 `SIGTERM`：容器里的 systemd 收到后重新加载自己，要等
//! 90 秒才被强杀；虚拟机进程直接退出，对实例来说等于拔掉电源。

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use crate::config::{Driver, RuntimeConfig};

use super::launcher::Launcher;

/// 最多等这么久，给 unit 的 `TimeoutStopSec=90` 留出强制停止的时间（自定）。
const MAX_WAIT: Duration = Duration::from_secs(60);

/// 服务自己的任务都结束之后调用。只是停止或重启服务时什么也不做。
pub fn on_exit(rt: &RuntimeConfig) {
    if rt.driver != Driver::Real || !host_stopping() {
        return;
    }
    let wait = Duration::from_secs(rt.stop_timeout_secs).min(MAX_WAIT);
    let launcher = Arc::new(super::multi::MultiLauncher::for_config(rt));
    match tokio::runtime::Runtime::new() {
        Ok(r) => r.block_on(power_off(launcher, wait)),
        Err(e) => tracing::error!("宿主正在关机，但无法通知实例：{e}"),
    }
}

/// 关机、重启等任务排入后，systemd 报告 `stopping`。不由 systemd 管理的机器查不到，按否处理。
fn host_stopping() -> bool {
    Command::new("systemctl")
        .arg("is-system-running")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.stdout.trim_ascii() == b"stopping")
}

/// 同时请求全部沙箱关机，超过 `wait` 还没退出的强制停止。不清理现场：下次开机时与断电
/// 一样，按 `host_reboot` 换代。
async fn power_off(launcher: Arc<dyn Launcher>, wait: Duration) {
    let begin = Instant::now();
    let mut asked = BTreeSet::new();
    loop {
        // 正在启动的实例可能稍后才出现，所以每轮重新列出。
        let l = launcher.clone();
        let running = match tokio::task::spawn_blocking(move || l.running()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return tracing::error!("宿主正在关机，但无法列出实例：{e}"),
            Err(e) => return tracing::error!("宿主正在关机，但列出实例时中断：{e}"),
        };
        if running.is_empty() {
            if !asked.is_empty() {
                let secs = begin.elapsed().as_secs_f64();
                tracing::info!("{} 个实例已关机，用时 {secs:.1} 秒", asked.len());
            }
            return;
        }
        let force = begin.elapsed() >= wait;
        let mut calls = tokio::task::JoinSet::new();
        for rid in running {
            if !force && asked.contains(&rid) {
                continue;
            }
            if force {
                tracing::warn!("{rid} 没有在 {} 秒内关机，强制停止", wait.as_secs());
            } else {
                tracing::info!("宿主正在关机，请求 {rid} 关机");
            }
            let l = launcher.clone();
            calls.spawn(async move {
                let r = l.kill(&rid, force).await;
                (rid, r)
            });
        }
        while let Some(r) = calls.join_next().await {
            match r {
                Ok((rid, Ok(()))) => {
                    asked.insert(rid);
                }
                // 实例还没启动完时可能通知不到，下一轮再试。
                Ok((rid, Err(e))) => tracing::warn!("无法请求 {rid} 关机：{e}"),
                Err(e) => tracing::warn!("请求实例关机时中断：{e}"),
            }
        }
        if force {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::supervisor::launcher::{BridgeIo, Launched, SandboxState};
    use crate::supervisor::{DriverError, StartRequest, Stats};

    /// 沙箱号 → 正常关机要通知几次才退出，0 表示永远不退出。
    struct Fake {
        left: Mutex<BTreeMap<String, u32>>,
        log: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl Launcher for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn problem(&self) -> Option<String> {
            None
        }
        async fn launch(&self, _: &StartRequest) -> Result<Launched, DriverError> {
            unreachable!()
        }
        async fn bridge(&self, _: &str, _: &str) -> Result<BridgeIo, DriverError> {
            unreachable!()
        }
        async fn state(&self, _: &str) -> SandboxState {
            unreachable!()
        }
        fn running(&self) -> Result<Vec<String>, DriverError> {
            Ok(self.left.lock().unwrap().keys().cloned().collect())
        }
        async fn kill(&self, rid: &str, force: bool) -> Result<(), DriverError> {
            self.log.lock().unwrap().push((rid.into(), force));
            let mut left = self.left.lock().unwrap();
            match left.get_mut(rid) {
                Some(0) if !force => Ok(()),
                Some(n) if *n > 1 && !force => {
                    *n -= 1;
                    Err(DriverError::Failed("还没启动完".into()))
                }
                _ => {
                    left.remove(rid);
                    Ok(())
                }
            }
        }
        async fn destroy(&self, _: &str, _: &str) {
            unreachable!("现场留给下次开机处理")
        }
        async fn stats(&self, _: &str) -> Option<Stats> {
            None
        }
    }

    #[tokio::test]
    async fn asks_every_sandbox_and_forces_only_the_stuck_one() {
        let l = Arc::new(Fake {
            left: Mutex::new(
                [("a", 1), ("late", 2), ("stuck", 0)]
                    .map(|(k, v)| (k.into(), v))
                    .into(),
            ),
            log: Mutex::default(),
        });
        power_off(l.clone(), Duration::from_millis(1500)).await;
        assert!(l.running().unwrap().is_empty());
        let log = l.log.lock().unwrap().clone();
        let calls =
            |rid: &str| -> Vec<bool> { log.iter().filter(|c| c.0 == rid).map(|c| c.1).collect() };
        assert_eq!(calls("a"), [false]);
        assert_eq!(calls("late"), [false, false]);
        assert_eq!(calls("stuck"), [false, true]);
    }
}
