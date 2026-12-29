//! 真实驱动：启动器负责沙箱本身（虚拟机或容器），这里负责每代一条 daemon 连接、
//! 停止、派发与接回。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::protocol::JobInfo;
use crate::store::{Inbound, Store};

use super::conn::{self, Link};
use super::launcher::{Launched, Launcher, SandboxState};
use super::{BootInfo, DriverError, HostApi, StartRequest, Stats, SupEvent, Supervisor};

pub struct SandboxSupervisor {
    store: Arc<Store>,
    launcher: Arc<dyn Launcher>,
    api: Arc<dyn HostApi>,
    events: mpsc::UnboundedSender<SupEvent>,
    ready_timeout: Duration,
    links: Mutex<HashMap<String, Arc<Link>>>,
    stats: Arc<Mutex<HashMap<String, Stats>>>,
}

/// 宿主本次开机的 boot id。
pub fn host_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
}

impl SandboxSupervisor {
    pub fn new(
        store: Arc<Store>,
        launcher: Arc<dyn Launcher>,
        api: Arc<dyn HostApi>,
        events: mpsc::UnboundedSender<SupEvent>,
        ready_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            launcher,
            api,
            events,
            ready_timeout,
            links: Mutex::new(HashMap::new()),
            stats: Arc::new(Mutex::new(HashMap::new())),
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

    fn attach(
        &self,
        instance: &str,
        epoch: i64,
        runtime_id: &str,
        launched: Launched,
    ) -> Arc<Link> {
        let link = Link::new(instance, epoch, runtime_id, launched, self.store.clone());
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
                if let Some(mut s) = launcher.stats(&l2.runtime_id).await {
                    s.lan_address = l2.launched.lan_address.clone();
                    // 取样期间实例可能已停止或换代：持锁核对本连接仍有效再写，`detach`
                    // 先标记失效再删用量，不会留下旧代的数据。
                    let mut g = stats.lock().unwrap_or_else(|e| e.into_inner());
                    if l2.is_alive() {
                        g.insert(l2.instance.clone(), s);
                    }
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

    /// 等新启动的沙箱就绪。时限按 `patience` 加大时，有人提交了操作就不再多等，让他先做。
    async fn wait_ready(&self, req: &StartRequest, link: &Link) -> Result<(), DriverError> {
        let begin = Instant::now();
        let limit = self.ready_timeout * req.patience.max(1);
        let busy = || matches!(self.store.current_operation(&req.instance), Ok(Some(_)));
        let mut ready = link.connected(self.ready_timeout).await;
        while !ready
            && begin.elapsed() < limit
            && link.is_alive()
            && link.refused().is_none()
            && !busy()
        {
            ready = link.connected(Duration::from_secs(1)).await;
        }
        if ready {
            return Ok(());
        }
        // daemon 拒绝了握手：再试也一样，不重试。
        if let Some(why) = link.refused() {
            return Err(DriverError::Unavailable(why));
        }
        if !link.is_alive() {
            return Err(DriverError::Failed(
                "实例还没有就绪就退出了，原因见实例的 logs 目录".into(),
            ));
        }
        Err(DriverError::Failed(format!(
            "等了 {} 秒，实例里的 agent.service 还没有就绪。机器慢或同时启动的实例多时，\
             调大 [runtime] ready_timeout_secs；每次都这样时，检查基础系统和工具版本",
            begin.elapsed().as_secs()
        )))
    }

    async fn wait_stopped(&self, runtime_id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.launcher.state(runtime_id).await.is_gone() {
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
        if let Some(p) = self.launcher.problem_for(&req.instance) {
            return Err(DriverError::Unavailable(p));
        }
        // 旧代未确认退出时保留它的连接和现场，绝不能让两代同时使用同一个工作区。
        self.stop(&req.instance, true, Duration::from_secs(10))
            .await?;
        let launched = self.launcher.launch(&req).await?;
        let link = self.attach(&req.instance, req.epoch, &req.runtime_id, launched.clone());
        if let Err(e) = self.wait_ready(&req, &link).await {
            self.stop(&req.instance, true, Duration::from_secs(10))
                .await?;
            return Err(e);
        }
        if self.tracks_boot_id() {
            let _ = self.store.set_boot_id(
                &req.instance,
                self.launcher.boot_id(&req.instance).as_deref(),
            );
        }
        Ok(BootInfo {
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
        // 上次停止超时后沙箱可能已经自己退出，这时通知不到它不算失败，继续清理。
        if let Err(e) = self.launcher.kill(&link.runtime_id, force).await
            && !self.launcher.state(&link.runtime_id).await.is_gone()
        {
            return Err(e);
        }
        let wait = if force {
            Duration::from_secs(10)
        } else {
            timeout
        };
        if !self.wait_stopped(&link.runtime_id, wait).await {
            if !force {
                return Err(DriverError::Timeout);
            }
            return Err(DriverError::Failed("强制停止后沙箱仍在运行".into()));
        }
        self.launcher.destroy(instance, &link.runtime_id).await;
        self.detach(instance, &link);
        Ok(())
    }

    async fn has_exited(&self, instance: &str) -> bool {
        match self.link(instance) {
            Some(link) => self.launcher.state(&link.runtime_id).await.is_gone(),
            None => true,
        }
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

    fn is_connected(&self, instance: &str) -> bool {
        self.link(instance).is_some_and(|l| l.is_connected())
    }

    fn stats(&self, instance: &str) -> Option<Stats> {
        let link = self.link(instance).filter(|l| l.is_alive());
        let sampled = self
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance)
            .cloned();
        let Some(link) = link else {
            return sampled;
        };
        let mut s = sampled.unwrap_or_else(|| Stats {
            lan_address: link.launched.lan_address.clone(),
            ..Default::default()
        });
        s.tools = link.launched.tools.clone();
        s.protocol = link.protocol();
        Some(s)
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
        self.launcher.exec(instance, &link.runtime_id, argv).await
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

    async fn adopt(
        &self,
        instance: &str,
        epoch: i64,
        runtime_id: &str,
    ) -> Result<bool, DriverError> {
        if let Some(problem) = self.launcher.problem_for(instance) {
            return Err(DriverError::Unavailable(problem));
        }
        let Some(launched) = self.launcher.adopt(instance, runtime_id).await else {
            match self.launcher.state(runtime_id).await {
                SandboxState::Running => {
                    return Err(DriverError::Failed("运行中的沙箱与本地记录不符".into()));
                }
                // 节点不可用，查不到沙箱状态：不清理，留到节点回来再接回（18）。
                SandboxState::Unknown => {
                    return Err(DriverError::Unavailable("node_offline：节点不可用".into()));
                }
                SandboxState::Stopped | SandboxState::Missing => {}
            }
            self.launcher.destroy(instance, runtime_id).await;
            return Ok(false);
        };
        let link = self.attach(instance, epoch, runtime_id, launched);
        if !link.connected(self.ready_timeout).await {
            // 业务服务可能仍在运行。保留连接任务和停机入口，避免并发启动第二个沙箱；
            // 实例暂停，连接任务之后握手成功时恢复（runtime.md 暂停）。
            let why = link.refused().unwrap_or_else(|| "沙箱未完成握手".into());
            self.store
                .set_state(instance, "paused", Some(&why))
                .map_err(|e| DriverError::Failed(e.to_string()))?;
            // 握手可能恰好在上面两步之间完成。
            if link.is_connected() {
                let _ = self.store.resume_paused(instance, Some(epoch));
            }
            return Err(DriverError::Paused(why));
        }
        tracing::info!(instance, epoch, "已接回运行中的沙箱");
        Ok(true)
    }

    fn tracks_boot_id(&self) -> bool {
        self.launcher.name() == "real"
    }

    fn boot_id(&self, instance: &str) -> Option<String> {
        self.launcher.boot_id(instance)
    }

    async fn reap(&self, instance: &str, runtime_id: &str) -> Result<(), DriverError> {
        if let Some(p) = self.launcher.problem_for(instance) {
            return Err(DriverError::Unavailable(p));
        }
        match self.launcher.state(runtime_id).await {
            // 容器先从 runc 删掉，网络命名空间和目录后删。清理停在这中间时接着清完，
            // 否则它们一直留在宿主上。
            SandboxState::Missing if !self.launcher.leftover(instance, runtime_id) => {
                return Ok(());
            }
            SandboxState::Missing => {}
            SandboxState::Running => {
                tracing::warn!(instance, runtime_id, "现场仍有不该运行的沙箱，强制停止");
                self.launcher.kill(runtime_id, true).await?;
                if !self.wait_stopped(runtime_id, Duration::from_secs(10)).await {
                    return Err(DriverError::Failed("强制停止后沙箱仍在运行".into()));
                }
            }
            SandboxState::Stopped => {}
            SandboxState::Unknown => {
                return Err(DriverError::Unavailable("node_offline：节点不可用".into()));
            }
        }
        self.launcher.destroy(instance, runtime_id).await;
        Ok(())
    }
}
