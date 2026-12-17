//! 运行时：模型循环、宿主接口、提醒与上下文构造（见 docs/implementation/runtime.md）。

pub mod admin_cli;
pub mod agent_loop;
pub mod context;
pub mod host_api;
pub mod provider;
pub mod schedule;
pub mod store_backend;
pub mod store_ext;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::broadcast::error::RecvError;

use crate::config::ModelConnection;
use crate::store::Store;
use crate::supervisor::Supervisor;

use agent_loop::{AgentLoop, is_loop_state};
use provider::Client;

/// 模型循环共用的设置。模型连接可随 `SIGHUP` 更新。
pub struct Settings {
    pub models: RwLock<Vec<ModelConnection>>,
    pub foreground_timeout: Duration,
    pub message_grace: Duration,
}

/// 为每个运行中且驱动报告存活的实例保持一个模型循环（按实例与代次）。
pub struct Manager {
    store: Arc<Store>,
    sup: Arc<dyn Supervisor>,
    client: Arc<Client>,
    pub settings: Arc<Settings>,
    loops: Mutex<HashMap<String, (i64, tokio::task::JoinHandle<()>)>>,
}

impl Manager {
    pub fn new(
        store: Arc<Store>,
        sup: Arc<dyn Supervisor>,
        settings: Settings,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            store,
            sup,
            client: Arc::new(Client::new()?),
            settings: Arc::new(settings),
            loops: Mutex::new(HashMap::new()),
        }))
    }

    pub fn set_models(&self, models: Vec<ModelConnection>) {
        *self
            .settings
            .models
            .write()
            .unwrap_or_else(|e| e.into_inner()) = models;
    }

    /// 启动管理任务和提醒计时器。只在支持派发的驱动上运行模型循环。
    pub fn spawn(self: &Arc<Self>) {
        schedule::spawn(self.store.clone());
        if !self.sup.supports_dispatch() {
            tracing::info!("当前驱动不执行脚本，模型循环不启动");
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let mut rx = this.store.subscribe();
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                this.scan();
                tokio::select! {
                    r = rx.recv() => {
                        if let Err(RecvError::Closed) = r {
                            return;
                        }
                    }
                    _ = tick.tick() => {}
                }
            }
        });
    }

    fn scan(&self) {
        let Ok(list) = self.store.list_instances(false) else {
            return;
        };
        let mut loops = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        loops.retain(|_, (_, h)| !h.is_finished());
        for inst in list {
            if !inst.enabled || !is_loop_state(&inst.state) || !self.sup.is_alive(&inst.id) {
                continue;
            }
            if loops.get(&inst.id).is_some_and(|(e, _)| *e == inst.epoch) {
                continue;
            }
            if let Some((_, old)) = loops.remove(&inst.id) {
                old.abort();
            }
            let l = AgentLoop {
                id: inst.id.clone(),
                epoch: inst.epoch,
                store: self.store.clone(),
                sup: self.sup.clone(),
                client: self.client.clone(),
                settings: self.settings.clone(),
            };
            loops.insert(inst.id.clone(), (inst.epoch, tokio::spawn(l.run())));
        }
    }
}
pub use crate::manage::peers::auto_reply_allowed;
