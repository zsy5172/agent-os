//! 真实驱动：启动器负责沙箱本身（生产为 runsc），这里负责每代一条 daemon 连接、
//! 启动脚本的等待、停止、派发与接回。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::protocol::{BootState, JobInfo};
use crate::store::{Inbound, Store, StoreError};

use super::conn::{self, Link};
use super::launcher::{Launcher, SandboxState};
use super::{BootInfo, DriverError, HostApi, StartRequest, Stats, SupEvent, Supervisor};

const READY_TIMEOUT: Duration = Duration::from_secs(30);

pub struct SandboxSupervisor {
    store: Arc<Store>,
    launcher: Arc<dyn Launcher>,
    api: Arc<dyn HostApi>,
    events: mpsc::UnboundedSender<SupEvent>,
    links: Mutex<HashMap<String, Arc<Link>>>,
    stats: Arc<Mutex<HashMap<String, Stats>>>,
    foreground_timeout: Duration,
}

/// 宿主本次开机的 boot id。
pub fn host_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
}

fn describe(exit: Option<i32>, signal: Option<&str>) -> String {
    match (exit, signal) {
        (Some(0), _) => "ok".into(),
        (Some(c), _) => format!("exit {c}"),
        (None, Some(s)) => format!("killed by {s}"),
        _ => "done".into(),
    }
}

impl SandboxSupervisor {
    pub fn new(
        store: Arc<Store>,
        launcher: Arc<dyn Launcher>,
        api: Arc<dyn HostApi>,
        events: mpsc::UnboundedSender<SupEvent>,
        foreground_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            launcher,
            api,
            events,
            links: Mutex::new(HashMap::new()),
            stats: Arc::new(Mutex::new(HashMap::new())),
            foreground_timeout,
        })
    }

    pub fn launcher(&self) -> &Arc<dyn Launcher> {
        &self.launcher
    }

    fn link(&self, instance: &str) -> Option<Arc<Link>> {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance)
            .cloned()
    }

    fn attach(&self, instance: &str, epoch: i64, runsc_id: &str, lan: Option<String>) -> Arc<Link> {
        let link = Link::new(instance, epoch, runsc_id, self.store.clone());
        let old = self
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(instance.into(), link.clone());
        if let Some(old) = old {
            old.mark_dead();
        }
        tokio::spawn(conn::run(
            link.clone(),
            self.launcher.clone(),
            self.store.clone(),
            self.api.clone(),
            self.events.clone(),
        ));
        // 用量：每 5 秒取一次，连接结束后停止。
        let (launcher, stats, l2) = (self.launcher.clone(), self.stats.clone(), link.clone());
        tokio::spawn(async move {
            while l2.is_alive() {
                if let Some(mut s) = launcher.stats(&l2.runsc_id).await {
                    s.lan_address = lan.clone();
                    stats
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(l2.instance.clone(), s);
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        link
    }

    fn detach(&self, instance: &str, link: &Arc<Link>) {
        link.mark_dead();
        let mut g = self.links.lock().unwrap_or_else(|e| e.into_inner());
        if g.get(instance).is_some_and(|l| Arc::ptr_eq(l, link)) {
            g.remove(instance);
        }
        self.stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
    }

    /// 等待启动脚本：前台软超时内退出则返回结果，否则转为后台作业（06）。
    async fn wait_boot(&self, instance: &str, job: &str) -> String {
        let deadline = Instant::now() + self.foreground_timeout;
        loop {
            match self.store.get_job(instance, job) {
                Ok(j) if j.state != "running" => {
                    return describe(j.exit_code, j.signal.as_deref());
                }
                Ok(_) | Err(StoreError::NotFound) => {}
                Err(e) => return format!("unknown: {e}"),
            }
            if Instant::now() >= deadline {
                let _ = self.store.boot_to_background(instance, job);
                return format!("moved to background as job {job}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait_stopped(&self, runsc_id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.launcher.state(runsc_id).await != SandboxState::Running {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[async_trait]
impl Supervisor for SandboxSupervisor {
    fn name(&self) -> &'static str {
        self.launcher.name()
    }

    async fn start(&self, req: StartRequest) -> Result<BootInfo, DriverError> {
        if let Some(p) = self.launcher.problem() {
            return Err(DriverError::Unavailable(p));
        }
        if let Some(old) = self.link(&req.instance) {
            old.begin_stop();
            let _ = self.launcher.kill(&old.runsc_id, true).await;
            self.wait_stopped(&old.runsc_id, Duration::from_secs(10))
                .await;
            self.launcher.destroy(&req.instance, &old.runsc_id).await;
            self.detach(&req.instance, &old);
        }
        let launched = self.launcher.launch(&req).await?;
        let link = self.attach(
            &req.instance,
            req.epoch,
            &req.runsc_id,
            launched.lan_address.clone(),
        );
        let Some(boot) = link.connected(READY_TIMEOUT).await else {
            link.begin_stop();
            let _ = self.launcher.kill(&req.runsc_id, true).await;
            self.wait_stopped(&req.runsc_id, Duration::from_secs(10))
                .await;
            self.launcher.destroy(&req.instance, &req.runsc_id).await;
            self.detach(&req.instance, &link);
            return Err(DriverError::Failed(
                "agent.service 未就绪，请检查 systemd 镜像和工具版本".into(),
            ));
        };
        if self.tracks_boot_id() {
            let _ = self
                .store
                .set_boot_id(&req.instance, host_boot_id().as_deref());
        }
        let boot_script = match boot {
            BootState::None => "none".into(),
            BootState::Skipped => "skipped".into(),
            BootState::Exited { exit, signal, .. } => describe(exit, signal.as_deref()),
            BootState::Running { job } => self.wait_boot(&req.instance, &job).await,
        };
        Ok(BootInfo {
            boot_script,
            lan_address: launched.lan_address,
        })
    }

    async fn stop(
        &self,
        instance: &str,
        force: bool,
        timeout: Duration,
    ) -> Result<(), DriverError> {
        let Some(link) = self.link(instance) else {
            return Ok(());
        };
        link.begin_stop();
        self.launcher.kill(&link.runsc_id, force).await?;
        let wait = if force {
            Duration::from_secs(10)
        } else {
            timeout
        };
        if !self.wait_stopped(&link.runsc_id, wait).await {
            if !force {
                return Err(DriverError::Timeout);
            }
            return Err(DriverError::Failed("强制停止后沙箱仍在运行".into()));
        }
        self.launcher.destroy(instance, &link.runsc_id).await;
        self.detach(instance, &link);
        Ok(())
    }

    async fn cancel_job(&self, instance: &str, job_id: &str) -> Result<(), DriverError> {
        let link = self
            .link(instance)
            .ok_or_else(|| DriverError::Unavailable("实例未运行".into()))?;
        link.cancel(job_id).await?;
        Ok(())
    }

    fn wake(&self, _instance: &str, _inbound: &Inbound, _source: &str, _body: &str) {
        // 模型循环订阅数据库通知，来信入库即被唤醒。
    }

    fn is_alive(&self, instance: &str) -> bool {
        self.link(instance).is_some_and(|l| l.is_alive())
    }

    fn stats(&self, instance: &str) -> Option<Stats> {
        self.stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance)
            .cloned()
    }

    fn supports_dispatch(&self) -> bool {
        true
    }

    async fn exec(
        &self,
        instance: &str,
        epoch: i64,
        argv: &[String],
    ) -> Result<super::launcher::ExecIo, DriverError> {
        let Some(link) = self.link(instance) else {
            return Err(DriverError::Unavailable("实例没有运行".into()));
        };
        if link.epoch != epoch || !link.is_alive() {
            return Err(DriverError::Unavailable("实例已换代或已停止".into()));
        }
        self.launcher.exec(instance, &link.runsc_id, argv).await
    }

    async fn dispatch(
        &self,
        instance: &str,
        epoch: i64,
        job: &str,
        decision: i64,
        script: &[u8],
    ) -> Result<(), DriverError> {
        let link = self
            .link(instance)
            .filter(|l| l.epoch == epoch && l.is_alive())
            .ok_or_else(|| DriverError::Unavailable("实例未运行".into()))?;
        link.dispatch(job, decision, script).await.map(|_| ())
    }

    async fn query_job(&self, instance: &str, job: &str) -> Result<Option<JobInfo>, DriverError> {
        let link = self
            .link(instance)
            .ok_or_else(|| DriverError::Unavailable("实例未运行".into()))?;
        link.query(job).await
    }

    async fn adopt(&self, instance: &str, epoch: i64, runsc_id: &str) -> Result<bool, DriverError> {
        if let Some(problem) = self.launcher.problem() {
            return Err(DriverError::Unavailable(problem));
        }
        let Some(launched) = self.launcher.adopt(instance, runsc_id).await else {
            if self.launcher.state(runsc_id).await == SandboxState::Running {
                return Err(DriverError::Failed("运行中的沙箱与本地记录不符".into()));
            }
            self.launcher.destroy(instance, runsc_id).await;
            return Ok(false);
        };
        let link = self.attach(instance, epoch, runsc_id, launched.lan_address);
        if link.connected(READY_TIMEOUT).await.is_none() {
            // 业务服务可能仍在运行。保留连接任务和停机入口，避免并发启动第二个沙箱。
            return Err(DriverError::Unavailable(
                "沙箱未完成握手，已暂停派发。请检查 agent.service 和协议版本".into(),
            ));
        }
        tracing::info!(instance, epoch, "已接回运行中的沙箱");
        Ok(true)
    }

    fn tracks_boot_id(&self) -> bool {
        self.launcher.name() == "runsc"
    }

    async fn reap(&self, instance: &str, runsc_id: &str) -> Result<(), DriverError> {
        if let Some(p) = self.launcher.problem() {
            return Err(DriverError::Unavailable(p));
        }
        match self.launcher.state(runsc_id).await {
            SandboxState::Missing => return Ok(()),
            SandboxState::Running => {
                tracing::warn!(instance, runsc_id, "停用的实例仍有运行中的沙箱，强制停止");
                self.launcher.kill(runsc_id, true).await?;
                if !self.wait_stopped(runsc_id, Duration::from_secs(10)).await {
                    return Err(DriverError::Failed("强制停止后沙箱仍在运行".into()));
                }
            }
            SandboxState::Stopped => {}
        }
        self.launcher.destroy(instance, runsc_id).await;
        Ok(())
    }
}
