//! 实例驱动接口。管理端和模型循环通过它操作实例：`sandbox` 是真实驱动
//! （虚拟机和容器，见 `docs/implementation/runtime.md`），`sim` 是进程内模拟，
//! 供开发和前端联调。

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::store::{Inbound, RuntimeSettings};

pub mod conn;
pub mod idmap;
pub mod isolation;
pub mod launcher;
pub mod multi;
pub mod network;
pub mod nodes;
pub mod oci;
pub mod poweroff;
pub mod rootfs;
pub mod runc;
mod sandbox;
mod sim;
pub mod tools;
pub mod vm;

pub use sandbox::{SandboxSupervisor, host_boot_id};
pub use sim::SimSupervisor;

/// 驱动向生命周期报告的事件。
#[derive(Debug, Clone)]
pub enum SupEvent {
    /// 沙箱不是因宿主要求而停止（PID 1 退出）。
    Exited { instance: String, epoch: i64 },
}

/// 实例内 CLI 经 bridge 发来的请求的处理结果。
#[derive(Debug, Clone, Default)]
pub struct CallReply {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub meta: Option<Box<serde_json::Value>>,
}

impl CallReply {
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            code: 0,
            stdout: stdout.into(),
            ..Default::default()
        }
    }
    pub fn err(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            code,
            stderr: stderr.into(),
            ..Default::default()
        }
    }
}

#[async_trait]
pub trait HostApi: Send + Sync {
    async fn call(
        &self,
        instance: &str,
        epoch: i64,
        job: Option<String>,
        args: Vec<String>,
        stdin: Vec<u8>,
    ) -> CallReply;
}

#[derive(Debug, Clone)]
pub struct StartRequest {
    pub instance: String,
    pub epoch: i64,
    pub runtime_id: String,
    /// 工作区 ID。远端节点按它在本机拼出路径，不用 `workspace`（18）。
    pub workspace_id: String,
    pub workspace: PathBuf,
    /// 联网实例的固定地址（20）。离线实例为空。
    pub address: Option<String>,
    pub runtime: RuntimeSettings,
    /// 重建系统目录（`admin_reset`、`first_start`）。
    pub reset_system: bool,
    /// 就绪时限的倍数，至少为 1。自动重试时逐次加大（runtime.md 启动失败后重试）。
    pub patience: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BootInfo {
    pub lan_address: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub pids: Option<u64>,
    pub lan_address: Option<String>,
    /// 本代挂载的工具版本（runtime.md 的“工具版本”）。
    pub tools: Option<String>,
    /// 与本代 daemon 协商出的协议版本。
    pub protocol: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("停止超时")]
    Timeout,
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
    /// 接回的沙箱握手未完成，实例已暂停（runtime.md 暂停）。
    #[error("{0}")]
    Paused(String),
}

impl DriverError {
    /// 实例所属节点当前不可用（18）。消息以 `node_offline` 开头。
    pub fn is_node_offline(&self) -> bool {
        matches!(self, DriverError::Unavailable(m) if m.starts_with("node_offline"))
    }
}

#[async_trait]
pub trait Supervisor: Send + Sync {
    fn name(&self) -> &'static str;
    async fn start(&self, req: StartRequest) -> Result<BootInfo, DriverError>;
    async fn stop(&self, instance: &str, force: bool, timeout: Duration)
    -> Result<(), DriverError>;
    /// 停止超时之后，沙箱是否已经自己退出。节点离线、查不到时返回假。
    async fn has_exited(&self, instance: &str) -> bool {
        let _ = instance;
        false
    }
    async fn cancel_job(&self, instance: &str, job_id: &str) -> Result<(), DriverError>;
    /// 新来信已入库。等待中的实例应被唤醒。
    fn wake(&self, instance: &str, inbound: &Inbound, source: &str, body: &str);
    fn is_alive(&self, instance: &str) -> bool;
    /// 保留中的代次可能暂时失联，重连前不发起新推理。
    fn is_connected(&self, instance: &str) -> bool {
        self.is_alive(instance)
    }
    fn stats(&self, instance: &str) -> Option<Stats>;
    /// 是否能派发脚本（模型循环只在支持派发的驱动上运行）。
    fn supports_dispatch(&self) -> bool {
        false
    }
    /// 派发一段脚本到本代实例，见 04。
    async fn dispatch(
        &self,
        instance: &str,
        epoch: i64,
        job: &str,
        decision: i64,
        script: &[u8],
    ) -> Result<(), DriverError> {
        let _ = (instance, epoch, job, decision, script);
        Err(DriverError::Unavailable("驱动不支持派发".into()))
    }
    /// 查询 daemon 记录的作业状态。`Ok(None)` 表示 daemon 不知道这个作业。
    async fn query_job(
        &self,
        instance: &str,
        job: &str,
    ) -> Result<Option<crate::protocol::JobInfo>, DriverError> {
        let _ = (instance, job);
        Err(DriverError::Unavailable("驱动不支持查询".into()))
    }
    /// 区分接回成功、沙箱已停止和沙箱仍在但服务不可用。
    async fn adopt(
        &self,
        instance: &str,
        epoch: i64,
        runtime_id: &str,
    ) -> Result<bool, DriverError> {
        let _ = (instance, epoch, runtime_id);
        Ok(false)
    }
    /// 清理不该运行的沙箱：停用实例残留的（停机途中服务退出），以及停止或启动时现场上
    /// 的其他代（18）。仍在运行就强制停止，已停止就删除，不存在时什么也不做。
    async fn reap(&self, instance: &str, runtime_id: &str) -> Result<(), DriverError> {
        let _ = (instance, runtime_id);
        Ok(())
    }
    /// 在本代实例内以 root 启动一个进程（13：Codex 执行服务）。实例不在该代次运行时拒绝。
    async fn exec(
        &self,
        instance: &str,
        epoch: i64,
        argv: &[String],
    ) -> Result<launcher::ExecIo, DriverError> {
        let _ = (instance, epoch, argv);
        Err(DriverError::Unavailable("驱动不支持在实例内执行".into()))
    }
    /// 是否记录宿主 boot id，用来区分 `host_reboot` 与 `init_crash`（14）。
    fn tracks_boot_id(&self) -> bool {
        false
    }
    /// 实例所在节点当前的启动标识（18）。只在 `tracks_boot_id` 时有意义。
    fn boot_id(&self, instance: &str) -> Option<String> {
        let _ = instance;
        host_boot_id()
    }
}
