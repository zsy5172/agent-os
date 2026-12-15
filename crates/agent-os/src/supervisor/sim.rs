//! 进程内模拟驱动，用于开发和测试。启动即就绪。回声模式下，收到 `console`
//! 来信后写一段 `agent reply` 脚本、观察和已送达的回复，便于前端开发。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;

use super::{BootInfo, DriverError, StartRequest, Stats, Supervisor};
use crate::store::{CONSOLE, Inbound, Observation, Store};
use crate::util::random_id;

pub struct SimSupervisor {
    store: Weak<Store>,
    alive: Mutex<HashSet<String>>,
    echo: bool,
    /// 测试用：停止时模拟超时。
    stop_hangs: Mutex<HashSet<String>>,
}

impl SimSupervisor {
    pub fn new(store: &Arc<Store>, echo: bool) -> Self {
        Self {
            store: Arc::downgrade(store),
            alive: Mutex::default(),
            echo,
            stop_hangs: Mutex::default(),
        }
    }

    /// 测试用：令该实例的非强制停止超时。
    pub fn hang_on_stop(&self, instance: &str, hang: bool) {
        let mut s = self.stop_hangs.lock().unwrap_or_else(|e| e.into_inner());
        if hang {
            s.insert(instance.into());
        } else {
            s.remove(instance);
        }
    }

    /// 测试用：模拟宿主机重启后沙箱消失。
    pub fn forget(&self, instance: &str) {
        self.alive().remove(instance);
    }

    fn alive(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.alive.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl Supervisor for SimSupervisor {
    fn name(&self) -> &'static str {
        "sim"
    }

    async fn start(&self, req: StartRequest) -> Result<BootInfo, DriverError> {
        self.alive().insert(req.instance.clone());
        Ok(BootInfo {
            boot_script: if req.skip_boot_script {
                "skipped".into()
            } else {
                "none".into()
            },
            lan_address: None,
        })
    }

    async fn stop(
        &self,
        instance: &str,
        force: bool,
        timeout: Duration,
    ) -> Result<(), DriverError> {
        let hangs = self
            .stop_hangs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(instance);
        if hangs && !force {
            tokio::time::sleep(timeout).await;
            return Err(DriverError::Timeout);
        }
        self.alive().remove(instance);
        Ok(())
    }

    async fn cancel_job(&self, instance: &str, _job_id: &str) -> Result<(), DriverError> {
        if self.is_alive(instance) {
            Ok(())
        } else {
            Err(DriverError::Failed("实例未运行".into()))
        }
    }

    fn wake(&self, instance: &str, inbound: &Inbound, source: &str, body: &str) {
        if !self.echo || source != CONSOLE || inbound.duplicate || !self.is_alive(instance) {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            return;
        };
        let instance = instance.to_string();
        let msg = inbound.message_id.clone();
        let text = format!("收到：{body}");
        tokio::spawn(async move {
            let _ = echo(&store, &instance, &msg, &text);
        });
    }

    fn is_alive(&self, instance: &str) -> bool {
        self.alive().contains(instance)
    }

    fn stats(&self, instance: &str) -> Option<Stats> {
        self.is_alive(instance).then(Stats::default)
    }
}

fn echo(store: &Store, instance: &str, msg: &str, text: &str) -> crate::store::Result<()> {
    store.set_state(instance, "executing", None)?;
    let script_id = random_id("s");
    let script = format!("agent reply --to {msg} <<'TEXT'\n{text}\nTEXT\n");
    store.record_script(instance, &script_id, &script, None)?;
    let (out_id, _) = store.record_outbound(instance, "reply", msg, text)?;
    store.record_observation(
        instance,
        &Observation {
            script_id,
            stdout: format!("[delivered {out_id}]\n"),
            exit: Some(0),
            ..Default::default()
        },
    )?;
    store.set_state(instance, "waiting", None)?;
    Ok(())
}
