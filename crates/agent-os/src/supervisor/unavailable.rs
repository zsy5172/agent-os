//! 默认的 runsc 驱动。尚未实现：启动类操作失败，实例进入 `error`，不执行任何脚本。

use std::time::Duration;

use async_trait::async_trait;

use super::{BootInfo, DriverError, StartRequest, Stats, Supervisor};
use crate::store::Inbound;

pub struct UnavailableSupervisor;

pub const MESSAGE: &str =
    "runsc 驱动尚未实现，实例无法启动。开发和测试可在配置中设置 driver = \"sim\"";

#[async_trait]
impl Supervisor for UnavailableSupervisor {
    fn name(&self) -> &'static str {
        "runsc"
    }

    async fn start(&self, _req: StartRequest) -> Result<BootInfo, DriverError> {
        Err(DriverError::Unavailable(MESSAGE.into()))
    }

    async fn stop(
        &self,
        _instance: &str,
        _force: bool,
        _timeout: Duration,
    ) -> Result<(), DriverError> {
        Ok(())
    }

    async fn cancel_job(&self, _instance: &str, _job_id: &str) -> Result<(), DriverError> {
        Err(DriverError::Unavailable(MESSAGE.into()))
    }

    fn wake(&self, _instance: &str, _inbound: &Inbound, _source: &str, _body: &str) {}

    fn is_alive(&self, _instance: &str) -> bool {
        false
    }

    fn stats(&self, _instance: &str) -> Option<Stats> {
        None
    }
}
