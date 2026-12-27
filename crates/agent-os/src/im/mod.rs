//! 即时消息入口（22）。实现记录见 docs/implementation/im-entry.md。
//!
//! 入口和凭据存数据库，管理页增删改；每个外部会话经 `instance_routes` 绑定一个实例，
//! 路由名为 `<入口名>:<会话键>`。

pub mod adapter;
pub mod attach;
pub mod feishu;
pub mod inbound;
pub mod outbound;
pub mod secret;
pub mod wecom;

use std::sync::Arc;
use std::time::{Duration, Instant};

/// 支持的适配器类型。
pub const ADAPTERS: &[&str] = &["feishu", "wecom-bot"];

/// 注册内置适配器：飞书和企业微信智能机器人。
pub fn register_builtin(shared: &Shared) {
    shared.register("feishu", Arc::new(feishu::FeishuFactory::default()));
    shared.register("wecom-bot", Arc::new(wecom::WecomFactory::default()));
}

/// 单个附件的默认上限：两个平台的下载上限都是 100 MB（22 的“附件”）。
pub const DEFAULT_MAX_ATTACHMENT: i64 = 100 * 1024 * 1024;

/// 入口名：小写字母开头，1–32 个小写字母、数字或连字符；不能占用内置入口名。
pub fn valid_entry_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && !matches!(name, "console" | "agent" | "system")
}

/// 适配器给出的会话键：1–200 个可见 ASCII 字符。
pub fn valid_chat_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 200 && key.bytes().all(|b| b.is_ascii_graphic())
}

/// 平台用户 ID：1–200 个可见 ASCII 字符。
pub fn valid_user_id(id: &str) -> bool {
    valid_chat_key(id)
}

pub fn route(entry: &str, chat_key: &str) -> String {
    format!("{entry}:{chat_key}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn im_notification_tracks_outage_not_retry() {
        let im = Shared::default();
        im.set_state("wecom", "connecting", None);
        let began = im.status("wecom").unwrap().outage.unwrap().began;
        assert!(
            im.due_outage("wecom", began + Duration::from_secs(299))
                .is_none()
        );
        im.set_state("wecom", "error", Some("连接失败".into()));
        im.set_state("wecom", "connecting", None);
        let due = began + PUSH_AFTER_OUTAGE;
        let key = im.due_outage("wecom", due).unwrap();
        im.mark_outage_notified("wecom", &key);
        assert!(im.due_outage("wecom", due).is_none());
        im.set_state("wecom", "connected", None);
        assert!(im.due_outage("wecom", due).is_none());
        im.set_state("wecom", "connecting", None);
        let began = im.status("wecom").unwrap().outage.unwrap().began;
        assert_ne!(
            im.due_outage("wecom", began + PUSH_AFTER_OUTAGE).unwrap(),
            key
        );
    }

    #[test]
    fn entry_names() {
        assert!(valid_entry_name("feishu"));
        assert!(valid_entry_name("wecom-2"));
        assert!(!valid_entry_name("console"));
        assert!(!valid_entry_name("Feishu"));
        assert!(!valid_entry_name("2feishu"));
        assert!(!valid_entry_name(""));
        assert!(!valid_entry_name("a:b"));
    }
}

/// 各入口的连接状态，网关写、管理页读。
#[derive(Debug, Clone, serde::Serialize)]
pub struct EntryStatus {
    /// `stopped`、`connecting`、`connected`、`needs_secret`、`replaced`、`error`。
    pub state: String,
    pub last_error: Option<String>,
    pub since: String,
    /// 最近一次断线到恢复的区间。
    pub last_outage: Option<(String, String)>,
    #[serde(skip)]
    outage: Option<Outage>,
}

#[derive(Debug, Clone)]
struct Outage {
    key: String,
    began: Instant,
    notified: bool,
}

const PUSH_AFTER_OUTAGE: Duration = Duration::from_secs(300);

/// 管理模块和网关共用的状态：入口状态和“入口设置已变”的通知。
#[derive(Default)]
pub struct Shared {
    board: std::sync::Mutex<std::collections::HashMap<String, EntryStatus>>,
    pub changed: tokio::sync::Notify,
    factories:
        std::sync::Mutex<std::collections::HashMap<String, Arc<dyn adapter::AdapterFactory>>>,
    /// 同一来信进度的最短间隔，默认 10 秒（22）。测试可以调小。
    progress_every: std::sync::Mutex<Option<std::time::Duration>>,
    /// 同一 Main 的入口替换或积压刷新不能重复发送同一条出站记录。
    active_sends: Active,
    /// 恢复待处理来信时，不与已经持有平台临时附件地址的任务重复写入工作区。
    active_inbound: Active,
    /// 入口任务切换和补发积压时也维持同一会话串行。
    chat_locks: std::sync::Mutex<ChatLocks>,
}

type ChatLocks = std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>;
type Active = Arc<std::sync::Mutex<std::collections::HashSet<i64>>>;

struct Claim {
    active: Active,
    id: i64,
}

impl Claim {
    fn take(active: &Active, id: i64) -> Option<Self> {
        let mut ids = active.lock().unwrap_or_else(|e| e.into_inner());
        ids.insert(id).then(|| Self {
            active: active.clone(),
            id,
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl Shared {
    fn chat_lock(&self, route: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.chat_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lock) = locks.get(route).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(route.into(), Arc::downgrade(&lock));
        lock
    }

    pub fn status(&self, entry: &str) -> Option<EntryStatus> {
        self.board
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(entry)
            .cloned()
    }

    pub fn set_state(&self, entry: &str, state: &str, error: Option<String>) {
        let mut b = self.board.lock().unwrap_or_else(|e| e.into_inner());
        let t = crate::util::now();
        let prev = b.get(entry).cloned();
        let outage = if matches!(state, "connecting" | "error") {
            Some(
                prev.as_ref()
                    .and_then(|state| state.outage.clone())
                    .unwrap_or_else(|| Outage {
                        key: crate::util::random_id("im-outage-"),
                        began: Instant::now(),
                        notified: false,
                    }),
            )
        } else {
            None
        };
        let mut last_outage = prev.as_ref().and_then(|p| p.last_outage.clone());
        if state == "connected"
            && let Some(p) = &prev
            && p.state != "connected"
            && p.state != "stopped"
        {
            last_outage = Some((p.since.clone(), t.clone()));
        }
        if prev.as_ref().is_some_and(|p| p.state == state) && error.is_none() {
            return;
        }
        b.insert(
            entry.to_string(),
            EntryStatus {
                state: state.to_string(),
                last_error: error,
                since: t,
                last_outage,
                outage,
            },
        );
    }

    fn due_outage(&self, entry: &str, now: Instant) -> Option<String> {
        let board = self.board.lock().unwrap_or_else(|e| e.into_inner());
        let outage = board.get(entry)?.outage.as_ref()?;
        (!outage.notified && now.saturating_duration_since(outage.began) >= PUSH_AFTER_OUTAGE)
            .then(|| outage.key.clone())
    }

    fn mark_outage_notified(&self, entry: &str, key: &str) {
        if let Some(outage) = self
            .board
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(entry)
            .and_then(|s| s.outage.as_mut())
            && outage.key == key
        {
            outage.notified = true;
        }
    }

    pub fn remove(&self, entry: &str) {
        self.board
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(entry);
    }
}

impl Shared {
    /// 注册适配器类型。服务启动时注册飞书和企业微信，测试注册模拟适配器。
    pub fn register(&self, adapter: &str, f: Arc<dyn adapter::AdapterFactory>) {
        self.factories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(adapter.to_string(), f);
        self.changed.notify_one();
    }

    fn factory(&self, adapter: &str) -> Option<Arc<dyn adapter::AdapterFactory>> {
        self.factories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(adapter)
            .cloned()
    }

    pub fn progress_every(&self) -> std::time::Duration {
        self.progress_every
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or(std::time::Duration::from_secs(10))
    }

    pub fn set_progress_every(&self, d: std::time::Duration) {
        *self
            .progress_every
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(d);
    }

    /// 管理页可以选择的适配器：内置的两种和已注册的。
    pub fn adapter_known(&self, adapter: &str) -> bool {
        ADAPTERS.contains(&adapter)
            || self
                .factories
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(adapter)
    }
}

struct Running {
    updated_at: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

struct EntryStatusSink {
    shared: Arc<Shared>,
    entry: String,
}

impl adapter::StatusSink for EntryStatusSink {
    fn set(&self, state: &str, error: Option<String>) {
        self.shared.set_state(&self.entry, state, error);
    }
}

/// 附件库的留存期限（自定）。
const ATTACHMENT_TTL: chrono::Duration = chrono::Duration::days(30);

/// 网关：按数据库里的入口启动和停止连接任务、出站发送任务。
pub struct Gateway {
    ctl: Arc<crate::manage::Control>,
    running: std::sync::Mutex<std::collections::HashMap<String, Running>>,
}

impl Gateway {
    /// 在当前 tokio 运行时上启动网关。入口设置变化时由 `Shared::changed` 唤醒。
    pub fn spawn(ctl: Arc<crate::manage::Control>) -> Arc<Self> {
        let g = Arc::new(Self {
            ctl,
            running: std::sync::Mutex::default(),
        });
        let me = g.clone();
        tokio::spawn(async move {
            let mut last_gc = std::time::Instant::now() - std::time::Duration::from_secs(3600);
            loop {
                if let Err(e) = me.reconcile() {
                    tracing::warn!("即时消息入口核对失败：{e:#}");
                }
                if last_gc.elapsed() >= std::time::Duration::from_secs(3600) {
                    me.gc_attachments();
                    last_gc = std::time::Instant::now();
                }
                tokio::select! {
                    _ = me.ctl.im.changed.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
                }
            }
        });
        g
    }

    fn reconcile(&self) -> anyhow::Result<()> {
        let rows = self
            .ctl
            .im_entry_rows()
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let names: std::collections::HashSet<String> =
            rows.iter().map(|r| r.name.clone()).collect();
        running.retain(|name, _| names.contains(name));
        for e in rows {
            let secret = self.ctl.im_secret(&e);
            let factory = self.ctl.im.factory(&e.adapter);
            let want = e.enabled && secret.is_some() && factory.is_some();
            let current = running.get(&e.name).map(|r| r.updated_at.clone());
            if !want {
                running.remove(&e.name);
                let (state, err) = if secret.is_none() {
                    ("needs_secret", None)
                } else if factory.is_none() && e.enabled {
                    ("error", Some("这个适配器在本版本中不可用".to_string()))
                } else {
                    ("stopped", None)
                };
                self.ctl.im.set_state(&e.name, state, err);
                continue;
            }
            if current.as_deref() == Some(e.updated_at.as_str()) {
                if let Some(outage) = self.ctl.im.due_outage(&e.name, Instant::now()) {
                    crate::admin::push::queue_event(
                        &self.ctl.store.conn(),
                        &outage,
                        None,
                        "im_disconnected",
                    )?;
                    self.ctl.im.mark_outage_notified(&e.name, &outage);
                }
                continue;
            }
            running.remove(&e.name);
            self.ctl.im.set_state(&e.name, "stopped", None);
            let adapter = factory.expect("factory").create(adapter::EntryConfig {
                name: e.name.clone(),
                public_id: e.public_id.clone(),
                secret: secret.expect("secret"),
            });
            running.insert(
                e.name.clone(),
                Running {
                    updated_at: e.updated_at.clone(),
                    tasks: self.start(&e, adapter),
                },
            );
        }
        Ok(())
    }

    fn start(
        &self,
        entry_config: &crate::manage::im::EntryRow,
        adapter: Arc<dyn adapter::Adapter>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let entry = &entry_config.name;
        let outbox = outbound::Outbox::new(self.ctl.clone(), entry, adapter.clone());
        let inbox = inbound::Inbox::new(
            self.ctl.clone(),
            entry_config,
            adapter.clone(),
            outbox.clone(),
        );
        let status: Arc<dyn adapter::StatusSink> = Arc::new(EntryStatusSink {
            shared: self.ctl.im.clone(),
            entry: entry.to_string(),
        });
        let name = entry.to_string();
        let conn = {
            let inbox = inbox.clone();
            let ctl = self.ctl.clone();
            let auth_key = format!("im-auth:{}:{}", entry, entry_config.updated_at);
            tokio::spawn(async move {
                let mut failures = 0u32;
                loop {
                    status.set("connecting", None);
                    let sink: Arc<dyn adapter::InboundSink> = inbox.clone();
                    match adapter.run(sink, status.clone()).await {
                        Ok(()) => failures = 0,
                        Err(adapter::AdapterError::Replaced) => {
                            status.set("replaced", Some("同一机器人的连接被别处替换".into()));
                            return;
                        }
                        Err(adapter::AdapterError::Auth(m)) => {
                            status.set("error", Some(format!("凭据被拒绝：{m}")));
                            let res = crate::admin::push::queue_event(
                                &ctl.store.conn(),
                                &auth_key,
                                None,
                                "im_disconnected",
                            );
                            if res.is_ok() {
                                let current =
                                    ctl.im.status(&name).and_then(|s| s.outage.map(|o| o.key));
                                if let Some(key) = current {
                                    ctl.im.mark_outage_notified(&name, &key);
                                }
                            } else {
                                tracing::warn!(entry = %name, "即时消息入口故障通知未排队");
                            }
                            return;
                        }
                        Err(e) => {
                            failures += 1;
                            status.set("error", Some(e.to_string()));
                        }
                    }
                    // 断线重连：1 秒起，最长 60 秒（自定）。
                    let wait = (1u64 << failures.min(6)).min(60);
                    tracing::info!(entry = %name, "{wait} 秒后重连");
                    tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                }
            })
        };
        let out = tokio::spawn(outbox.run());
        let resume = tokio::spawn(inbox.resume());
        vec![conn, out, resume]
    }

    /// 删除超过留存期限且没有待处理来信引用的附件（自定：创建后 30 天）。
    fn gc_attachments(&self) {
        let cutoff = crate::util::fmt_time(chrono::Utc::now() - ATTACHMENT_TTL);
        let digests: Vec<String> = {
            let conn = self.ctl.store.conn();
            conn.prepare(
                "SELECT digest FROM attachments WHERE purged_at IS NULL AND created_at < ?1",
            )
            .and_then(|st| {
                st.query_map([&cutoff], |r| r.get(0))
                    .and_then(|it| it.collect::<crate::db::Result<Vec<String>>>())
            })
            .unwrap_or_default()
        };
        let pending: i64 = self
            .ctl
            .store
            .conn()
            .query_row("SELECT COUNT(*) FROM im_pending", (), |r| r.get(0))
            .unwrap_or(1);
        if pending > 0 {
            return;
        }
        for d in digests {
            let _ = self.ctl.store.purge_im_media(&d, &cutoff);
        }
    }
}
