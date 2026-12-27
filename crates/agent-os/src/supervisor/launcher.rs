//! 沙箱启动器：创建、核对、停止沙箱，并为宿主打开一条到 daemon 的 bridge。
//! 生产用虚拟机和容器（`multi.rs` 按实例的运行方式分派）。[`ProcessLauncher`] 把 `agent daemon` 直接作为宿主
//! 子进程运行，没有隔离，只供测试使用，配置文件不能选择它（A01）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::{Child, Command};

use super::{DriverError, StartRequest, Stats};

/// 沙箱当前状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxState {
    Running,
    Stopped,
    Missing,
    /// 所属节点当前不可用，查不到真实状态（18）。不等于已停止。
    Unknown,
}

impl SandboxState {
    /// 确定已经不在运行。`Unknown` 不算。
    pub fn is_gone(self) -> bool {
        matches!(self, SandboxState::Stopped | SandboxState::Missing)
    }
}

pub type BoxRead = Box<dyn tokio::io::AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;

/// 一个可结束、可等待的进程（18：本机子进程或远端节点上的进程）。
#[async_trait]
pub trait Proc: Send {
    /// 结束进程并等待它退出。
    async fn kill(&mut self) -> std::io::Result<()>;
    /// 只发出结束，不等待。
    fn start_kill(&mut self) -> std::io::Result<()>;
    /// 等待进程退出，返回退出码（被信号结束等没有退出码时为空）。
    async fn wait(&mut self) -> std::io::Result<Option<i32>>;
}

#[async_trait]
impl Proc for Child {
    async fn kill(&mut self) -> std::io::Result<()> {
        Child::kill(self).await
    }
    fn start_kill(&mut self) -> std::io::Result<()> {
        Child::start_kill(self)
    }
    async fn wait(&mut self) -> std::io::Result<Option<i32>> {
        Child::wait(self).await.map(|s| s.code())
    }
}

/// 一条 bridge：宿主写入 `stdin`，从 `stdout` 读取。
pub struct BridgeIo {
    pub child: Box<dyn Proc>,
    pub stdin: BoxWrite,
    pub stdout: BoxRead,
}

impl BridgeIo {
    pub fn spawn(mut cmd: Command) -> Result<Self, DriverError> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| DriverError::Failed(format!("无法启动 bridge：{e}")))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Ok(Self {
            child: Box::new(child),
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
        })
    }
}

/// 实例内一个新进程的标准流（13：执行中继）。stderr 单独交给调用方。
pub struct ExecIo {
    pub child: Box<dyn Proc>,
    pub stdin: BoxWrite,
    pub stdout: BoxRead,
    pub stderr: BoxRead,
}

impl ExecIo {
    pub fn spawn(mut cmd: Command) -> Result<Self, DriverError> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| DriverError::Failed(format!("无法启动实例内进程：{e}")))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        Ok(Self {
            child: Box::new(child),
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Launched {
    pub lan_address: Option<String>,
    /// 本代挂载的工具版本。
    pub tools: Option<String>,
}

#[async_trait]
pub trait Launcher: Send + Sync {
    fn name(&self) -> &'static str;
    /// 宿主检查失败的说明。`Some` 时驱动不可用。
    fn problem(&self) -> Option<String>;
    /// 某个实例所在节点的问题。默认与 `problem` 相同（18）。
    fn problem_for(&self, instance: &str) -> Option<String> {
        let _ = instance;
        self.problem()
    }
    /// 实例所在节点的主机启动标识，用来区分沙箱崩溃和主机重启（18）。
    fn boot_id(&self, instance: &str) -> Option<String> {
        let _ = instance;
        super::host_boot_id()
    }
    /// 准备目录、网络与 bundle 并启动沙箱，返回后仍需等待 daemon 握手。
    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError>;
    /// 打开一条到 daemon 的 bridge。
    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError>;
    /// 在实例内以 root 启动一个进程，工作目录 `/workspace`，连着它的标准流（13）。
    async fn exec(
        &self,
        instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        let _ = (instance, runtime_id, argv);
        Err(DriverError::Unavailable("启动器不支持在实例内执行".into()))
    }
    async fn state(&self, runtime_id: &str) -> SandboxState;
    /// 本机仍在运行的沙箱，供离线维护核对，不依赖 Main 记录的状态。查不了时报错，不当成
    /// 没有在运行。会运行外部命令并等待。
    fn running(&self) -> Result<Vec<String>, DriverError> {
        Err(DriverError::Unavailable(format!(
            "{} 不支持列出运行中的沙箱",
            self.name()
        )))
    }
    /// 请求正常关机或强制终止沙箱。
    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError>;
    /// 删除已停止的沙箱并清理本代网络。可以重复执行。
    async fn destroy(&self, instance: &str, runtime_id: &str);
    /// 沙箱已经不在时，这一代是否还有没清理完的东西（例如清理途中 Main 被强行结束）。
    /// 查不了时答有，再清理一次没有坏处。
    fn leftover(&self, _instance: &str, _runtime_id: &str) -> bool {
        true
    }
    async fn stats(&self, runtime_id: &str) -> Option<Stats>;
    /// 服务重启后接回仍在运行的沙箱时，取回它的网络地址等信息。
    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        let _ = instance;
        (self.state(runtime_id).await == SandboxState::Running).then(Launched::default)
    }
    /// 把宿主上的设备文件放进实例的同一路径，在 `/dev/aos/` 下建链接（24：容器）。`devices` 为
    /// （`/dev/aos/` 下的名字，宿主上的设备文件）。
    async fn add_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, PathBuf)],
    ) -> Result<(), DriverError> {
        let _ = (instance, runtime_id, devices);
        Err(DriverError::Unavailable(
            "这种运行方式不能直接放入设备文件".into(),
        ))
    }
    /// 把宿主上刚出现的网卡 `nic` 移进实例，用硬件名称作网卡名（24：容器）。返回实际的名字。
    async fn add_nic(
        &self,
        instance: &str,
        runtime_id: &str,
        nic: &str,
        hardware: &str,
    ) -> Result<String, DriverError> {
        let _ = (instance, runtime_id, nic, hardware);
        Err(DriverError::Unavailable(
            "这种运行方式不能直接放入网卡".into(),
        ))
    }
    /// 从实例里删去这些设备文件和链接。
    async fn remove_devices(
        &self,
        instance: &str,
        runtime_id: &str,
        devices: &[(String, PathBuf)],
    ) {
        let _ = (instance, runtime_id, devices);
    }
    /// 把宿主上挂好的 U 盘放进容器的 `/media/<名称>`（24 第 4 批）。`idmap` 为真时克隆成
    /// 映射到实例用户命名空间的挂载。
    async fn add_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        host: &std::path::Path,
        idmap: bool,
    ) -> Result<(), DriverError> {
        let _ = (instance, runtime_id, name, host, idmap);
        Err(DriverError::Unavailable(
            "这种运行方式不能直接放入 U 盘".into(),
        ))
    }
    /// 在容器里卸载 `/media/<名称>`。`lazy` 为假时仍被占用就返回以 `hardware_busy` 开头的
    /// `DriverError::Failed`。
    async fn remove_media(
        &self,
        instance: &str,
        runtime_id: &str,
        name: &str,
        lazy: bool,
    ) -> Result<(), DriverError> {
        let _ = (instance, runtime_id, name, lazy);
        Ok(())
    }
    /// 到实例内 daemon 的硬件通道（24：虚拟机，vsock 端口 1026）。
    async fn hw_channel(
        &self,
        instance: &str,
        runtime_id: &str,
    ) -> Result<tokio::net::UnixStream, DriverError> {
        let _ = (instance, runtime_id);
        Err(DriverError::Unavailable("这种运行方式没有硬件通道".into()))
    }
}

/// 只供测试：在宿主上直接运行 `agent daemon`。工作区与运行目录在数据目录里，
/// Bash 用宿主的 `/bin/bash`。
pub struct ProcessLauncher {
    agent: PathBuf,
    bash: PathBuf,
    data_dir: PathBuf,
    children: Mutex<HashMap<String, Child>>,
    workspaces: Mutex<HashMap<String, PathBuf>>,
}

impl ProcessLauncher {
    pub fn new(agent: &Path, bash: &Path, data_dir: &Path) -> Self {
        Self {
            agent: agent.to_path_buf(),
            bash: bash.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            children: Mutex::new(HashMap::new()),
            workspaces: Mutex::new(HashMap::new()),
        }
    }

    fn run_dir(&self, instance: &str) -> PathBuf {
        self.data_dir.join("instances").join(instance).join("run")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Child>> {
        self.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pid(&self, runtime_id: &str) -> Option<i32> {
        let mut g = self.lock();
        let child = g.get_mut(runtime_id)?;
        match child.try_wait() {
            Ok(None) => child.id().map(|p| p as i32),
            _ => None,
        }
    }
}

/// 启动 daemon，测试进程结束时它收到 `SIGTERM`，停掉作业后退出，不留在宿主上。
///
/// 父进程退出的信号跟着派生它的线程，运行时的线程会提前退出，所以由一个一直在的线程来派生。
fn spawn_tied(mut cmd: Command) -> std::io::Result<Child> {
    use rustix::process::{Signal, set_parent_process_death_signal};
    type Job = Box<dyn FnOnce() + Send>;
    static SPAWNER: std::sync::OnceLock<std::sync::mpsc::Sender<Job>> = std::sync::OnceLock::new();
    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || rx.into_iter().for_each(|job| job()));
        tx
    });
    // SAFETY: 只用 prctl 设置父进程退出信号，不分配内存或获取锁。
    unsafe {
        cmd.pre_exec(|| Ok(set_parent_process_death_signal(Some(Signal::TERM))?));
    }
    let rt = tokio::runtime::Handle::current();
    let (done, child) = std::sync::mpsc::channel();
    let _ = tx.send(Box::new(move || {
        let _in = rt.enter();
        let _ = done.send(cmd.spawn());
    }));
    child.recv().map_err(std::io::Error::other)?
}

#[async_trait]
impl Launcher for ProcessLauncher {
    fn name(&self) -> &'static str {
        "process"
    }

    fn problem(&self) -> Option<String> {
        None
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        let run = self.run_dir(&req.instance);
        // 每代一个新的运行目录，相当于沙箱的 tmpfs /run。
        let gen_dir = run.join(format!("e{}", req.epoch));
        std::fs::create_dir_all(&gen_dir).map_err(|e| DriverError::Failed(e.to_string()))?;
        std::fs::create_dir_all(&req.workspace).map_err(|e| DriverError::Failed(e.to_string()))?;
        // 脚本里的 `agent` 指向本启动器使用的同一个二进制。
        let bin_dir = self
            .agent
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let path = format!("{bin_dir}:/usr/local/bin:/usr/bin:/bin");
        let mut cmd = Command::new(&self.agent);
        cmd.arg("daemon")
            .args(["--instance", &req.instance])
            .args(["--epoch", &req.epoch.to_string()])
            .arg("--run-dir")
            .arg(&gen_dir)
            .arg("--workspace")
            .arg(&req.workspace)
            .arg("--bash")
            .arg(&self.bash)
            .args(["--path", &path]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child =
            spawn_tied(cmd).map_err(|e| DriverError::Failed(format!("无法启动 daemon：{e}")))?;
        self.lock().insert(req.runtime_id.clone(), child);
        self.workspaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.runtime_id.clone(), req.workspace.clone());
        Ok(Launched::default())
    }

    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        let epoch = runtime_id.rsplit("-e").next().unwrap_or("0");
        let mut cmd = Command::new(&self.agent);
        cmd.arg("bridge").env(
            crate::guest::RUN_DIR_ENV,
            self.run_dir(instance).join(format!("e{epoch}")),
        );
        BridgeIo::spawn(cmd)
    }

    async fn exec(
        &self,
        _instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        if self.state(runtime_id).await != SandboxState::Running {
            return Err(DriverError::Unavailable("沙箱没有运行".into()));
        }
        let Some((prog, args)) = argv.split_first() else {
            return Err(DriverError::Failed("命令为空".into()));
        };
        let dir = self
            .workspaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(runtime_id)
            .cloned();
        let mut cmd = Command::new(prog);
        cmd.args(args);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        ExecIo::spawn(cmd)
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        let mut g = self.lock();
        match g.get_mut(runtime_id) {
            None => SandboxState::Missing,
            Some(c) => match c.try_wait() {
                Ok(None) => SandboxState::Running,
                _ => SandboxState::Stopped,
            },
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        if let Some(pid) = self.pid(runtime_id) {
            let sig = if force {
                rustix::process::Signal::KILL
            } else {
                rustix::process::Signal::TERM
            };
            if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                let _ = rustix::process::kill_process(pid, sig);
            }
        }
        Ok(())
    }

    async fn destroy(&self, _instance: &str, runtime_id: &str) {
        let child = self.lock().remove(runtime_id);
        if let Some(mut c) = child {
            let _ = c.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), c.wait()).await;
        }
    }

    async fn stats(&self, _runtime_id: &str) -> Option<Stats> {
        None
    }

    /// 同一个启动器里仍在运行的 daemon 可以接回（远端节点重连时，18）。
    async fn adopt(&self, _instance: &str, runtime_id: &str) -> Option<Launched> {
        (self.state(runtime_id).await == SandboxState::Running).then(Launched::default)
    }
}
