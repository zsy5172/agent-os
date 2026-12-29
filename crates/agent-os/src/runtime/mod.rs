//! 运行时：模型循环、宿主接口、提醒与上下文构造（见 docs/implementation/runtime.md）。

pub mod admin_cli;
pub mod agent_loop;
pub mod backend_cli;
pub mod codex_loop;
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
use codex_loop::CodexLoop;

use crate::backend::codex::Hub;
use provider::Client;

/// 模型循环共用的设置。模型连接可随 `SIGHUP` 更新。
pub struct Settings {
    pub models: RwLock<Vec<ModelConnection>>,
    pub foreground_timeout: Duration,
    pub message_grace: Duration,
    /// 一对实例每小时的消息上限，适用于原生工具模式的自动回复（17）。
    pub peer_limit: i64,
}

/// 一个实例的循环：（代次，主后端，任务）。
type LoopTask = (i64, String, tokio::task::JoinHandle<()>);

/// 为每个运行中且驱动报告存活的实例保持一个模型循环（按实例与代次）。
pub struct Manager {
    store: Arc<Store>,
    sup: Arc<dyn Supervisor>,
    client: Arc<Client>,
    pub settings: Arc<Settings>,
    /// 每个实例的循环：（代次，主后端，任务）。
    loops: Mutex<HashMap<String, LoopTask>>,
    /// Codex 主后端（13）：Hub 与实例间消息每小时上限。未配置 `[codex]` 时为空。
    codex: RwLock<Option<(Arc<Hub>, i64)>>,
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
            codex: RwLock::new(None),
        }))
    }

    pub fn set_models(&self, models: Vec<ModelConnection>) {
        *self
            .settings
            .models
            .write()
            .unwrap_or_else(|e| e.into_inner()) = models;
    }

    /// 启用 Codex 主后端。
    pub fn set_codex(&self, hub: Arc<Hub>, peer_limit: i64) {
        *self.codex.write().unwrap_or_else(|e| e.into_inner()) = Some((hub, peer_limit));
    }

    pub fn codex(&self) -> Option<Arc<Hub>> {
        self.codex
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(h, _)| h.clone())
    }

    /// 启动管理任务和提醒计时器。只在支持派发的驱动上运行模型循环。
    pub fn spawn(self: &Arc<Self>) {
        schedule::spawn(self.store.clone());
        if let Some(hub) = self.codex() {
            hub.start_all();
            hub.spawn_env_reaper();
        }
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
        loops.retain(|_, (_, _, h)| !h.is_finished());
        let codex = self.codex.read().unwrap_or_else(|e| e.into_inner()).clone();
        for inst in list {
            // Codex 主后端循环在暂停期间继续重试核对（runtime.md 暂停）。
            let paused_codex = inst.state == "paused" && inst.backend == "codex";
            if !inst.enabled
                || !(is_loop_state(&inst.state) || paused_codex)
                || !self.sup.is_alive(&inst.id)
            {
                continue;
            }
            if loops
                .get(&inst.id)
                .is_some_and(|(e, b, _)| *e == inst.epoch && *b == inst.backend)
            {
                continue;
            }
            // 服务重启后接回沙箱时，连接还没建立。等连上再启动，否则会当成执行环境有故障。
            if !self.sup.is_connected(&inst.id) {
                continue;
            }
            // 保留尚在收尾的 Codex 循环，直到其任务真正退出。丢弃 JoinHandle 只会
            // 脱离任务而不停止它，立即启动新循环会让两者并行操作主会话。
            if loops
                .get(&inst.id)
                .is_some_and(|(_, backend, _)| backend == "codex")
            {
                continue;
            }
            if let Some((_, _, old)) = loops.remove(&inst.id) {
                old.abort();
            }
            let task = if inst.backend == "codex" {
                // 没有配置 `[codex]` 时不启动任何循环；交接预检会拒绝这种配置。
                let Some((hub, peer_limit)) = &codex else {
                    continue;
                };
                let l = CodexLoop {
                    id: inst.id.clone(),
                    epoch: inst.epoch,
                    store: self.store.clone(),
                    hub: hub.clone(),
                    peer_limit: *peer_limit,
                };
                tokio::spawn(l.run())
            } else {
                let l = AgentLoop {
                    id: inst.id.clone(),
                    epoch: inst.epoch,
                    store: self.store.clone(),
                    sup: self.sup.clone(),
                    client: self.client.clone(),
                    settings: self.settings.clone(),
                    native_rejected: Default::default(),
                };
                tokio::spawn(l.run())
            };
            loops.insert(inst.id.clone(), (inst.epoch, inst.backend.clone(), task));
        }
    }
}
pub use crate::manage::peers::auto_reply_allowed;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FakeSup, fixture};

    #[tokio::test]
    async fn replacement_waits_for_old_codex_cleanup() {
        let fx = fixture();
        let m = Manager::new(
            fx.store.clone(),
            Arc::new(FakeSup::default()),
            Settings {
                models: RwLock::new(vec![]),
                foreground_timeout: Duration::from_secs(1),
                message_grace: Duration::ZERO,
                peer_limit: 60,
            },
        )
        .unwrap();
        // 同代已切回原生，旧 Codex 循环还在收尾。
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        let old = tokio::spawn(async move {
            let _ = wait.await;
        });
        m.loops
            .lock()
            .unwrap()
            .insert(fx.id.clone(), (fx.epoch, "codex".into(), old));
        m.scan();
        assert_eq!(m.loops.lock().unwrap()[&fx.id].1, "codex");
        done.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !m.loops.lock().unwrap()[&fx.id].2.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        m.scan();
        let loops = m.loops.lock().unwrap();
        assert_eq!(loops[&fx.id].1, "native");
        loops[&fx.id].2.abort();
    }
}
