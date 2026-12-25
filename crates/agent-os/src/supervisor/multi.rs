//! 按运行方式分派的启动器（25，isolation.md 的“启动器分派”）。
//!
//! 启动前在 bundle 目录写 `isolation` 文件，其余调用只带 `runtime_id`，按这个文件
//! 交给对应的启动器。文件不存在时按 `gvisor` 处理，覆盖本功能之前的 bundle。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use super::launcher::{BridgeIo, ExecIo, Launched, Launcher, SandboxState};
use super::{DriverError, StartRequest, Stats};
use crate::store::Isolation;

pub struct MultiLauncher {
    data_dir: PathBuf,
    gvisor: Option<Arc<dyn Launcher>>,
    container: Option<Arc<dyn Launcher>>,
    kvm: Option<Arc<dyn Launcher>>,
}

impl MultiLauncher {
    pub fn new(
        data_dir: &Path,
        gvisor: Option<Arc<dyn Launcher>>,
        container: Option<Arc<dyn Launcher>>,
        kvm: Option<Arc<dyn Launcher>>,
    ) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            gvisor,
            container,
            kvm,
        }
    }

    /// 生产配置：本机检查通过的方式各建一个启动器。
    pub fn for_config(rt: &crate::config::RuntimeConfig) -> Self {
        let gvisor = Arc::new(super::runsc::RunscLauncher::new(rt)) as Arc<dyn Launcher>;
        let container = Arc::new(super::runc::RuncLauncher::new(rt)) as Arc<dyn Launcher>;
        let kvm = Arc::new(super::vm::VmLauncher::new(rt)) as Arc<dyn Launcher>;
        Self::new(&rt.data_dir, Some(gvisor), Some(container), Some(kvm))
    }

    fn slot(&self, i: Isolation) -> Option<&Arc<dyn Launcher>> {
        match i {
            Isolation::Gvisor => self.gvisor.as_ref(),
            Isolation::Container => self.container.as_ref(),
            Isolation::Kvm => self.kvm.as_ref(),
        }
    }

    fn bundle_dir(&self, instance: &str, runtime_id: &str) -> PathBuf {
        self.data_dir
            .join("instances")
            .join(instance)
            .join("bundles")
            .join(runtime_id)
    }

    /// 这一代用的运行方式。读不到时按 `gvisor`。
    pub fn isolation_of(&self, runtime_id: &str) -> Isolation {
        super::nodes::instance_of(runtime_id)
            .and_then(|inst| {
                std::fs::read_to_string(self.bundle_dir(inst, runtime_id).join("isolation")).ok()
            })
            .and_then(|s| Isolation::parse(s.trim()))
            .unwrap_or_default()
    }

    fn of(&self, runtime_id: &str) -> Result<&Arc<dyn Launcher>, DriverError> {
        let i = self.isolation_of(runtime_id);
        self.slot(i).ok_or_else(|| unavailable(i))
    }

    fn write_marker(&self, req: &StartRequest) -> Result<(), DriverError> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = self.bundle_dir(&req.instance, &req.runtime_id);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .and_then(|_| std::fs::write(dir.join("isolation"), req.runtime.isolation.as_str()))
            .map_err(|e| DriverError::Failed(format!("无法写入 bundle：{e}")))
    }
}

/// 本机三种运行方式里仍在运行的沙箱，与 `Launcher::running` 相同。离线命令不建启动器：
/// 建启动器会顺带清理工具版本，可能与正在运行的服务冲突。
pub fn running(rt: &crate::config::RuntimeConfig) -> std::io::Result<Vec<String>> {
    let mut v = super::oci::list_running(&rt.runsc, &rt.data_dir.join("runsc"))?;
    v.extend(super::oci::list_running(
        &rt.runc,
        &rt.data_dir.join("runc"),
    )?);
    v.extend(super::vm::running_vms(
        Path::new(super::vm::RUN_DIR),
        &rt.data_dir,
    )?);
    Ok(v)
}

fn unavailable(i: Isolation) -> DriverError {
    DriverError::Failed(format!("本机不能用{}运行实例", label(i)))
}

pub fn label(i: Isolation) -> &'static str {
    match i {
        Isolation::Kvm => "虚拟机",
        Isolation::Container => "容器",
        Isolation::Gvisor => "gVisor",
    }
}

#[async_trait]
impl Launcher for MultiLauncher {
    fn name(&self) -> &'static str {
        "runsc"
    }

    /// 所有方式都不可用时才算驱动不可用。
    fn problem(&self) -> Option<String> {
        let launchers: Vec<_> = Isolation::ALL
            .into_iter()
            .filter_map(|i| self.slot(i))
            .collect();
        if launchers.is_empty() {
            return Some("本机没有可用的运行方式".into());
        }
        if launchers.iter().any(|l| l.problem().is_none()) {
            return None;
        }
        launchers.first().and_then(|l| l.problem())
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        let i = req.runtime.isolation;
        let l = self.slot(i).ok_or_else(|| unavailable(i))?;
        if let Some(p) = l.problem() {
            return Err(DriverError::Failed(p));
        }
        self.write_marker(req)?;
        l.launch(req).await
    }

    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        self.of(runtime_id)?.bridge(instance, runtime_id).await
    }

    async fn exec(
        &self,
        instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        self.of(runtime_id)?.exec(instance, runtime_id, argv).await
    }

    fn running(&self) -> Result<Vec<String>, DriverError> {
        let mut out = Vec::new();
        for l in Isolation::ALL.into_iter().filter_map(|i| self.slot(i)) {
            out.extend(l.running()?);
        }
        Ok(out)
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        match self.of(runtime_id) {
            Ok(l) => l.state(runtime_id).await,
            // 这一代的方式本机已不可用：查不到它是否在运行。
            Err(_) => SandboxState::Missing,
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        self.of(runtime_id)?.kill(runtime_id, force).await
    }

    async fn destroy(&self, instance: &str, runtime_id: &str) {
        if let Ok(l) = self.of(runtime_id) {
            l.destroy(instance, runtime_id).await;
        }
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        self.of(runtime_id).ok()?.stats(runtime_id).await
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        self.of(runtime_id).ok()?.adopt(instance, runtime_id).await
    }

    async fn add_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, std::path::PathBuf)],
    ) -> Result<(), DriverError> {
        self.of(runtime_id)?
            .add_devices(instance, runtime_id, devices)
            .await
    }

    async fn add_nic(
        &self,
        instance: &str,
        runtime_id: &str,
        nic: &str,
        hardware: &str,
    ) -> Result<String, DriverError> {
        self.of(runtime_id)?
            .add_nic(instance, runtime_id, nic, hardware)
            .await
    }

    async fn remove_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, PathBuf)],
    ) {
        if let Ok(l) = self.of(runtime_id) {
            l.remove_devices(instance, runtime_id, devices).await;
        }
    }

    async fn hw_channel(
        &self,
        instance: &str,
        runtime_id: &str,
    ) -> Result<tokio::net::UnixStream, DriverError> {
        self.of(runtime_id)?.hw_channel(instance, runtime_id).await
    }

    async fn add_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        host: &std::path::Path,
        idmap: bool,
    ) -> Result<(), DriverError> {
        self.of(runtime_id)?
            .add_media(instance, runtime_id, name, host, idmap)
            .await
    }

    async fn remove_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        lazy: bool,
    ) -> Result<(), DriverError> {
        self.of(runtime_id)?
            .remove_media(instance, runtime_id, name, lazy)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只记录调用的启动器。
    struct Probe(&'static str, std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl Launcher for Probe {
        fn name(&self) -> &'static str {
            self.0
        }
        fn problem(&self) -> Option<String> {
            None
        }
        async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
            self.1
                .lock()
                .unwrap()
                .push(format!("launch {}", req.runtime_id));
            Ok(Launched::default())
        }
        async fn bridge(&self, _: &str, _: &str) -> Result<BridgeIo, DriverError> {
            Err(DriverError::Unavailable("probe".into()))
        }
        fn running(&self) -> Result<Vec<String>, DriverError> {
            Ok(vec![format!("aos-inst-{}-e1", self.0)])
        }
        async fn state(&self, id: &str) -> SandboxState {
            self.1.lock().unwrap().push(format!("state {id}"));
            SandboxState::Running
        }
        async fn kill(&self, _: &str, _: bool) -> Result<(), DriverError> {
            Ok(())
        }
        async fn destroy(&self, _: &str, _: &str) {}
        async fn stats(&self, _: &str) -> Option<Stats> {
            None
        }
    }

    fn req(isolation: Isolation, epoch: i64) -> StartRequest {
        let mut runtime = crate::testutil::runtime();
        runtime.isolation = isolation;
        StartRequest {
            instance: "inst-a".into(),
            epoch,
            runtime_id: format!("aos-inst-a-e{epoch}"),
            workspace_id: "ws-a".into(),
            workspace: PathBuf::from("/nonexistent"),
            address: None,
            runtime,
            reset_system: false,
        }
    }

    #[tokio::test]
    async fn dispatches_by_the_marker_in_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let g = Arc::new(Probe("g", Default::default()));
        let c = Arc::new(Probe("c", Default::default()));
        let m = MultiLauncher::new(dir.path(), Some(g.clone()), Some(c.clone()), None);
        m.launch(&req(Isolation::Container, 2)).await.unwrap();
        assert_eq!(m.isolation_of("aos-inst-a-e2"), Isolation::Container);
        assert_eq!(m.state("aos-inst-a-e2").await, SandboxState::Running);
        // 本功能之前的 bundle 没有标记，按 gVisor。
        assert_eq!(m.isolation_of("aos-inst-a-e1"), Isolation::Gvisor);
        m.state("aos-inst-a-e1").await;
        assert_eq!(
            *c.1.lock().unwrap(),
            ["launch aos-inst-a-e2", "state aos-inst-a-e2"]
        );
        assert_eq!(*g.1.lock().unwrap(), ["state aos-inst-a-e1"]);
        assert_eq!(m.running().unwrap(), ["aos-inst-c-e1", "aos-inst-g-e1"]);
        let e = m.launch(&req(Isolation::Kvm, 3)).await.unwrap_err();
        assert!(e.to_string().contains("虚拟机"), "{e}");
        assert!(
            !dir.path()
                .join("instances/inst-a/bundles/aos-inst-a-e3")
                .exists()
        );
    }
}
