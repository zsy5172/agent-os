//! 实例驱动接口。Runtime 的 runsc、bridge 与 init 尚未实现（12 的 P0、P2），
//! 管理端通过这个接口操作实例。

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::store::{Inbound, RuntimeSettings};

mod sim;
mod unavailable;

pub use sim::SimSupervisor;
pub use unavailable::{MESSAGE as UNAVAILABLE_MESSAGE, UnavailableSupervisor};

#[derive(Debug, Clone)]
pub struct StartRequest {
    pub instance: String,
    pub epoch: i64,
    pub runsc_id: String,
    pub workspace: PathBuf,
    pub runtime: RuntimeSettings,
    /// 重建系统目录（`admin_reset`、`first_start`）。
    pub reset_system: bool,
    pub skip_boot_script: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BootInfo {
    /// 启动脚本结果：`none`、`skipped`、`ok` 或失败说明。
    pub boot_script: String,
    pub lan_address: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
    pub pids: Option<u64>,
    pub lan_address: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("停止超时")]
    Timeout,
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Failed(String),
}

#[async_trait]
pub trait Supervisor: Send + Sync {
    fn name(&self) -> &'static str;
    async fn start(&self, req: StartRequest) -> Result<BootInfo, DriverError>;
    async fn stop(&self, instance: &str, force: bool, timeout: Duration)
    -> Result<(), DriverError>;
    async fn cancel_job(&self, instance: &str, job_id: &str) -> Result<(), DriverError>;
    /// 新来信已入库。等待中的实例应被唤醒。
    fn wake(&self, instance: &str, inbound: &Inbound, source: &str, body: &str);
    fn is_alive(&self, instance: &str) -> bool;
    fn stats(&self, instance: &str) -> Option<Stats>;
}
