//! Codex 后端（13）：宿主上每账号一个 app-server，实例内经中继运行执行服务。
//!
//! [`Hub`] 按账号管理 app-server 连接（启动、核对、退避重启、登录状态），按实例代次
//! 管理执行环境（版本核对、中继、`environment/add`）。线程层面的操作在 [`binding`]，
//! 回合的派发与结算在 `runtime::codex_loop`。

pub mod account;
pub mod binding;
pub mod fake;
pub mod instructions;
pub mod proto;
pub mod relay;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use account::{Conn, DeviceCode, Spawner};
use binding::Env;
use relay::{Limits, Live, Opener, Reaper, Relay};

use crate::backend::jsonrpc::Notification;
use crate::config::{CodexConfig, ModelConnection};
use crate::store::Store;
use crate::supervisor::Supervisor;

/// 执行服务的工作目录。
pub const WORKSPACE: &str = "/workspace";
/// 实例内版本核对的等待时间。
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 进程重启的退避（自定：1、2、4 … 60 秒）。
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub first: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            max: Duration::from_secs(60),
        }
    }
}

/// 一个账号的 app-server。
struct Slot {
    conn: watch::Sender<Option<Arc<Conn>>>,
    stop: watch::Sender<bool>,
    /// 进行中的设备码登录。
    login: Mutex<Option<String>>,
}

/// 一个实例代次的执行环境：中继监听与注册情况。
pub struct EnvBinding {
    pub instance: String,
    pub epoch: i64,
    pub account: String,
    pub env: Env,
    relay: Relay,
    /// 已在哪个连接上注册（连接重启后要重新注册）。
    registered: tokio::sync::Mutex<Option<u64>>,
}

impl EnvBinding {
    pub fn relay(&self) -> &Relay {
        &self.relay
    }
}

/// 环境 ID：`<实例 ID>-e<epoch>`。
pub fn env_id(instance: &str, epoch: i64) -> String {
    format!("{instance}-e{epoch}")
}

pub struct Hub {
    store: Arc<Store>,
    sup: Arc<dyn Supervisor>,
    cfg: CodexConfig,
    spawner: Arc<dyn Spawner>,
    backoff: Backoff,
    limits: Limits,
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    envs: tokio::sync::Mutex<HashMap<String, Arc<EnvBinding>>>,
    /// 服务正在退出：主后端循环与子会话驱动见到它就静默退出，不暂停、不记录、不唤醒。
    closing: AtomicBool,
}

impl Hub {
    pub fn new(
        store: Arc<Store>,
        sup: Arc<dyn Supervisor>,
        cfg: CodexConfig,
        spawner: Arc<dyn Spawner>,
        backoff: Backoff,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            sup,
            cfg,
            spawner,
            backoff,
            limits: Limits::default(),
            slots: Mutex::new(HashMap::new()),
            envs: tokio::sync::Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
        })
    }

    pub fn connected(&self, instance: &str) -> bool {
        self.sup.is_connected(instance)
    }

    pub fn config(&self) -> &CodexConfig {
        &self.cfg
    }

    pub fn version(&self) -> &str {
        &self.cfg.version
    }

    /// Codex 后端不可用的原因。
    pub fn unavailable(&self) -> Option<String> {
        self.spawner.unavailable()
    }

    /// 管理端显示的问题：不可用的原因，或不妨碍启动但会让 Codex 不能正常工作的问题
    /// （缺 `codex-code-mode-host`）。每次调用重新检查。
    pub fn problem(&self) -> Option<String> {
        self.unavailable().or_else(|| self.spawner.problem())
    }

    /// 为数据库里的每个账号启动 app-server。
    pub fn start_all(self: &Arc<Self>) {
        if self.unavailable().is_some() {
            return;
        }
        match self.store.codex_accounts() {
            Ok(list) => {
                for a in list {
                    self.ensure_account(&a.id);
                }
            }
            Err(e) => tracing::warn!("无法读取 Codex 账号：{e}"),
        }
    }

    /// 账号的 app-server 已在管理中，否则启动。
    pub fn ensure_account(self: &Arc<Self>, id: &str) {
        if self.unavailable().is_some() {
            return;
        }
        let mut slots = lock(&self.slots);
        if self.closing() || slots.contains_key(id) {
            return;
        }
        let (conn, _) = watch::channel(None);
        let (stop, _) = watch::channel(false);
        let slot = Arc::new(Slot {
            conn,
            stop,
            login: Mutex::new(None),
        });
        slots.insert(id.to_string(), slot.clone());
        let hub = self.clone();
        let id = id.to_string();
        tokio::spawn(async move { hub.run_account(id, slot).await });
    }

    /// 停止账号的 app-server（删除账号时）。
    pub async fn remove_account(&self, id: &str) {
        let slot = lock(&self.slots).remove(id);
        if let Some(s) = slot {
            // 新建账号的驱动可能还没第一次运行，没有订阅者时也要保留停止信号。
            s.stop.send_replace(true);
            if let Some(c) = s.conn.send_replace(None) {
                c.kill().await;
            }
        }
    }

    /// 服务是否正在退出（`shutdown` 已开始）。
    pub fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// 停止全部 app-server 和中继（服务退出）。先标记正在退出，再关 app-server，
    /// 免得还在运行的循环把关掉的连接当成核对失败。
    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let ids: Vec<String> = lock(&self.slots).keys().cloned().collect();
        for id in ids {
            self.remove_account(&id).await;
        }
        for (_, b) in self.envs.lock().await.drain() {
            b.relay.revoke();
        }
    }

    /// 账号当前的连接。
    pub fn conn(&self, account: &str) -> Result<Arc<Conn>, String> {
        let slot = lock(&self.slots).get(account).cloned();
        let Some(slot) = slot else {
            return Err(self
                .unavailable()
                .unwrap_or_else(|| format!("账号 {account} 没有 app-server")));
        };
        let c = slot.conn.borrow().clone();
        c.filter(|c| !c.rpc.is_closed())
            .ok_or_else(|| format!("账号 {account} 的 app-server 未就绪"))
    }

    /// 账号的 app-server 正在启动或重启，还没有可用的连接。服务刚启动时库里的账号
    /// 状态仍是上次的，不能用来判断；启动失败时状态会改为 `error`。
    pub fn starting(&self, account: &str) -> bool {
        lock(&self.slots)
            .get(account)
            .is_some_and(|s| s.conn.borrow().as_ref().is_none_or(|c| c.rpc.is_closed()))
    }

    /// 关注账号连接的变化。
    pub fn watch_conn(&self, account: &str) -> Option<watch::Receiver<Option<Arc<Conn>>>> {
        lock(&self.slots).get(account).map(|s| s.conn.subscribe())
    }

    /// 等账号连接就绪，最多 `timeout`。
    pub async fn wait_conn(&self, account: &str, timeout: Duration) -> Result<Arc<Conn>, String> {
        if let Some(mut rx) = self.watch_conn(account) {
            let _ = tokio::time::timeout(
                timeout,
                rx.wait_for(|c| c.as_ref().is_some_and(|c| !c.rpc.is_closed())),
            )
            .await;
        }
        self.conn(account)
    }

    async fn run_account(self: Arc<Self>, id: String, slot: Arc<Slot>) {
        let mut delay = self.backoff.first;
        let mut stop = slot.stop.subscribe();
        loop {
            if *stop.borrow() {
                break;
            }
            let Ok(acct) = self.store.codex_account(&id) else {
                break;
            };
            match Conn::open(self.spawner.as_ref(), &acct, &self.cfg.version).await {
                Ok(c) => {
                    delay = self.backoff.first;
                    let c = Arc::new(c);
                    let notes = c.rpc.subscribe();
                    self.refresh_account(&id, &c).await;
                    slot.conn.send_replace(Some(c.clone()));
                    let watcher = tokio::spawn(self.clone().watch_account(
                        id.clone(),
                        slot.clone(),
                        c.clone(),
                        notes,
                    ));
                    tokio::select! {
                        _ = c.rpc.closed() => {}
                        _ = stop.wait_for(|v| *v) => {}
                    }
                    watcher.abort();
                    slot.conn.send_replace(None);
                    c.kill().await;
                    *lock(&slot.login) = None;
                    if *stop.borrow() {
                        break;
                    }
                    tracing::warn!(account = %id, "app-server 已退出，稍后重启");
                    let _ = self.store.set_codex_account_status(
                        &id,
                        "error",
                        None,
                        Some("app-server 已退出，正在重启"),
                    );
                    self.block_sessions(&id);
                }
                Err(e) => {
                    tracing::warn!(account = %id, "app-server 启动失败：{e}");
                    let _ = self
                        .store
                        .set_codex_account_status(&id, "error", None, Some(&e));
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.wait_for(|v| *v) => break,
            }
            delay = (delay * 2).min(self.backoff.max);
        }
    }

    fn block_sessions(&self, account: &str) {
        match self.store.block_account_sessions(account) {
            Ok(ids) if !ids.is_empty() => {
                tracing::info!(account, sessions = ?ids, "账号不可用，会话改为 blocked");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("无法更新会话状态：{e}"),
        }
    }

    /// 读取登录状态写入数据库。
    async fn refresh_account(&self, id: &str, c: &Conn) {
        match c.read_account().await {
            Ok((status, ident)) => {
                let _ = self
                    .store
                    .set_codex_account_status(id, status, Some(ident.as_ref()), None);
                if status != "ready" {
                    self.block_sessions(id);
                }
            }
            Err(e) => {
                let _ = self
                    .store
                    .set_codex_account_status(id, "error", None, Some(&e));
            }
        }
    }

    async fn watch_account(
        self: Arc<Self>,
        id: String,
        slot: Arc<Slot>,
        c: Arc<Conn>,
        mut notes: tokio::sync::broadcast::Receiver<Notification>,
    ) {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let n = match notes.recv().await {
                Ok(n) => n,
                Err(RecvError::Lagged(_)) => {
                    self.refresh_account(&id, &c).await;
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            match n.method.as_str() {
                "account/login/completed" => {
                    let login = n.params["loginId"].as_str().map(str::to_string);
                    let pending = lock(&slot.login).clone();
                    // 设备码登录按 loginId 匹配；密钥登录没有 loginId。
                    if login.is_some() && login != pending {
                        continue;
                    }
                    *lock(&slot.login) = None;
                    if n.params["success"].as_bool() == Some(true) {
                        self.refresh_account(&id, &c).await;
                    } else {
                        let err = n.params["error"].as_str().unwrap_or("登录失败");
                        let _ =
                            self.store
                                .set_codex_account_status(&id, "logged_out", None, Some(err));
                    }
                }
                "account/updated" => self.refresh_account(&id, &c).await,
                _ => {}
            }
        }
    }

    /// ChatGPT 设备码登录。验证地址和一次性代码只返回给调用方。
    pub async fn login_chatgpt(&self, account: &str) -> Result<DeviceCode, String> {
        let c = self.conn(account)?;
        let code = account::start_device_login(&c).await?;
        if let Some(slot) = lock(&self.slots).get(account) {
            *lock(&slot.login) = Some(code.login_id.clone());
        }
        let _ = self
            .store
            .set_codex_account_status(account, "pending", None, None);
        Ok(code)
    }

    /// 官方密钥登录。
    pub async fn login_api_key(
        &self,
        account: &str,
        model: &ModelConnection,
    ) -> Result<(), String> {
        account::check_api_key_connection(model)?;
        let c = self.conn(account)?;
        account::api_key_login(&c, model).await?;
        self.refresh_account(account, &c).await;
        let a = self
            .store
            .codex_account(account)
            .map_err(|e| e.to_string())?;
        if a.status == "ready" {
            Ok(())
        } else {
            Err("密钥登录后账号仍未就绪".into())
        }
    }

    pub async fn logout(&self, account: &str) -> Result<(), String> {
        let c = self.conn(account)?;
        account::logout(&c).await?;
        let _ = self
            .store
            .set_codex_account_status(account, "logged_out", Some(None), None);
        self.block_sessions(account);
        Ok(())
    }

    /// 账号身份（`account/read` 的结果，存在数据库里）。
    pub fn identity(&self, account: &str) -> Option<Value> {
        self.store
            .codex_account(account)
            .ok()
            .and_then(|a| a.identity)
    }

    // ---- 执行环境 ----

    /// 实例本代的执行环境，注册在账号当前的连接上。需要时核对版本、开中继、注册。
    pub async fn env(
        &self,
        instance: &str,
        epoch: i64,
        account: &str,
    ) -> Result<(Arc<EnvBinding>, Arc<Conn>), String> {
        let conn = self.conn(account)?;
        let mut envs = self.envs.lock().await;
        let reuse = envs
            .get(instance)
            .filter(|b| b.epoch == epoch && b.account == account && !b.relay.revoked())
            .cloned();
        let b = match reuse {
            Some(b) => b,
            None => {
                if let Some(old) = envs.remove(instance) {
                    old.relay.revoke();
                }
                self.check_exec_version(instance, epoch).await?;
                let b = Arc::new(self.open_relay(instance, epoch, account).await?);
                envs.insert(instance.to_string(), b.clone());
                b
            }
        };
        drop(envs);
        let key = conn.serial;
        // 同一实例的 L2 与 L3 可以同时要求注册。同一连接的后到者复用第一次的结果。
        let mut registered = b.registered.lock().await;
        if b.relay.revoked() || conn.rpc.is_closed() {
            return Err("执行环境或账号连接已关闭".into());
        }
        if *registered != Some(key) {
            conn.request(
                "environment/add",
                json!({
                    "environmentId": b.env.id,
                    "execServerUrl": b.relay.url(),
                    "authBearerToken": b.relay.token(),
                }),
            )
            .await?;
            conn.request("environment/info", json!({"environmentId": b.env.id}))
                .await?;
            *registered = Some(key);
        }
        drop(registered);
        Ok((b, conn))
    }

    /// 撤销实例的执行环境（停止、重建、归档、换代）。
    pub async fn revoke(&self, instance: &str) {
        if let Some(b) = self.envs.lock().await.remove(instance) {
            b.relay.revoke();
        }
    }

    /// 主后端已经切回原生时，也要在其沙箱真正结束后回收共享中继。
    /// 独立巡检不阻塞主循环，也覆盖只有 L2 子会话的实例。
    pub fn spawn_env_reaper(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(hub) = weak.upgrade() else { break };
                if hub.closing() {
                    break;
                }
                hub.reap_retired_envs().await;
            }
        });
    }

    async fn reap_retired_envs(&self) {
        let bindings: Vec<_> = self
            .envs
            .lock()
            .await
            .iter()
            .map(|(id, b)| (id.clone(), b.epoch))
            .collect();
        if bindings.is_empty() {
            return;
        }
        let Ok(instances) = self.store.list_instances(false) else {
            return;
        };
        for (id, epoch) in bindings {
            if !instances
                .iter()
                .any(|i| i.id == id && i.epoch == epoch && (i.is_up() || i.state == "starting"))
            {
                // 这里只是快照；撤销前会重新核对，后来的绑定不受影响。
                self.retire_epoch(&id, epoch).await;
            }
        }
    }

    /// 主循环退出时回收已结束代次。主后端切换不是沙箱换代：仍运行的同代
    /// L2 子会话可以继续使用此执行环境。锁住注册表直到核对与撤销完成，
    /// 避免在核对后误删另一代的登记。
    pub async fn retire_epoch(&self, instance: &str, epoch: i64) {
        let mut envs = self.envs.lock().await;
        match self.store.detach_retired_sub_sessions(instance, epoch) {
            Ok(true) => {
                if envs.get(instance).is_some_and(|b| b.epoch == epoch)
                    && let Some(b) = envs.remove(instance)
                {
                    b.relay.revoke();
                }
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(instance, epoch, "核对 Codex 退出代次失败：{e}"),
        }
    }

    async fn check_exec_version(&self, instance: &str, epoch: i64) -> Result<(), String> {
        let argv = vec![self.cfg.exec_server.clone(), "--version".to_string()];
        let mut io = self
            .sup
            .exec(instance, epoch, &argv)
            .await
            .map_err(|e| format!("无法在实例内运行 {}：{e}", self.cfg.exec_server))?;
        drop(io.stdin);
        let mut out = String::new();
        let done = tokio::time::timeout(VERSION_TIMEOUT, async {
            let _ = (&mut io.stdout)
                .take(64 * 1024)
                .read_to_string(&mut out)
                .await;
            io.child.wait().await
        })
        .await;
        let _ = io.child.start_kill();
        if done.is_err() {
            return Err("实例内的版本核对超时".into());
        }
        match proto::cli_version(&out) {
            Some(v) if v == self.cfg.version => Ok(()),
            Some(v) => Err(format!(
                "实例内 codex 版本 {v} 与要求的 {} 不一致",
                self.cfg.version
            )),
            None => Err(format!(
                "无法读出实例内 codex 的版本：{}",
                out.lines().next().unwrap_or("")
            )),
        }
    }

    async fn open_relay(
        &self,
        instance: &str,
        epoch: i64,
        account: &str,
    ) -> Result<EnvBinding, String> {
        let sup = self.sup.clone();
        let inst = instance.to_string();
        let argv = relay::exec_argv(&self.cfg.exec_server);
        let opener: Opener = Arc::new(move |tag| {
            let sup = sup.clone();
            let inst = inst.clone();
            let argv = relay::tagged(&tag, &argv);
            Box::pin(async move {
                sup.exec(&inst, epoch, &argv)
                    .await
                    .map_err(|e| e.to_string())
            })
        });
        let sup = self.sup.clone();
        let inst = instance.to_string();
        let reaper: Reaper = Arc::new(move |tag| {
            let sup = sup.clone();
            let inst = inst.clone();
            Box::pin(async move {
                let argv = vec!["sh".to_string(), "-c".to_string(), relay::reap_script(&tag)];
                // 实例已停止或换代时 exec 被拒绝，关机流程会结束剩余进程。
                if let Ok(mut io) = sup.exec(&inst, epoch, &argv).await {
                    drop(io.stdin);
                    let _ = io.child.wait().await;
                }
            })
        });
        let store = self.store.clone();
        let sup = self.sup.clone();
        let inst = instance.to_string();
        let live: Live = Arc::new(move || {
            sup.is_alive(&inst)
                && store
                    .get_instance(&inst)
                    .is_ok_and(|i| i.epoch == epoch && !i.archived)
        });
        let id = env_id(instance, epoch);
        let relay = Relay::start(&id, opener, reaper, live, self.limits)
            .await
            .map_err(|e| format!("无法开启执行中继：{e}"))?;
        Ok(EnvBinding {
            instance: instance.to_string(),
            epoch,
            account: account.to_string(),
            env: Env {
                id,
                cwd: WORKSPACE.to_string(),
            },
            relay,
            registered: tokio::sync::Mutex::new(None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeCodex, Reply};
    use super::*;
    use crate::runtime::store_backend::NewSession;
    use crate::testutil::{FakeSup, Fixture, fixture};

    const V: &str = "0.178.0";

    struct T {
        fx: Fixture,
        fake: Arc<FakeCodex>,
        sup: Arc<FakeSup>,
        hub: Arc<Hub>,
    }

    fn setup() -> T {
        let fx = fixture();
        fx.store
            .create_codex_account("a1", "A", "chatgpt", None, 64000, None)
            .unwrap();
        let fake = FakeCodex::new(V);
        let sup = Arc::new(FakeSup::default());
        let hub = Hub::new(
            fx.store.clone(),
            sup.clone(),
            CodexConfig::default(),
            fake.spawner(),
            Backoff {
                first: Duration::from_millis(20),
                max: Duration::from_millis(80),
            },
        );
        T { fx, fake, sup, hub }
    }

    async fn until(mut f: impl FnMut() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("条件没有满足");
    }

    fn status(t: &T) -> (String, Option<String>) {
        let a = t.fx.store.codex_account("a1").unwrap();
        (a.status, a.diagnostic)
    }

    #[tokio::test]
    async fn stopping_before_the_first_poll_does_not_spawn_an_account() {
        let t = setup();
        t.hub.ensure_account("a1");
        let slot = lock(&t.hub.slots)["a1"].clone();
        t.hub.shutdown().await;
        assert!(*slot.stop.borrow());
        t.hub.ensure_account("a1");
        assert!(lock(&t.hub.slots).is_empty());
        tokio::task::yield_now().await;
        assert!(t.fake.calls("initialize").is_empty());
    }

    #[tokio::test]
    async fn starts_checks_config_and_reads_identity() {
        let t = setup();
        t.fake.log_in("eric@example.com");
        t.hub.start_all();
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        until(|| status(&t).0 == "ready").await;
        let a = t.fx.store.codex_account("a1").unwrap();
        assert_eq!(a.identity.unwrap()["email"], "eric@example.com");
        let init = &t.fake.calls("initialize")[0];
        assert_eq!(init["capabilities"]["experimentalApi"], true);
        assert_eq!(t.fake.calls("config/read").len(), 1);
    }

    #[tokio::test]
    async fn wrong_config_or_version_marks_account_error() {
        let t = setup();
        t.fake.set_bad_config(true);
        t.hub.ensure_account("a1");
        until(|| status(&t).0 == "error").await;
        assert!(status(&t).1.unwrap().contains("features.memories"));
        assert!(t.hub.conn("a1").is_err());

        // 换成版本不符：仍为 error，诊断说明版本。
        t.fake.set_bad_config(false);
        t.fake.set_version("0.177.0");
        until(|| status(&t).1.is_some_and(|d| d.contains("0.177.0"))).await;
        // 改正后退避重启成功。
        t.fake.set_version(V);
        until(|| status(&t).0 == "logged_out").await;
        assert!(t.hub.conn("a1").is_ok());
    }

    #[tokio::test]
    async fn device_code_login_completes_by_login_id() {
        let t = setup();
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        until(|| status(&t).0 == "logged_out").await;
        let code = t.hub.login_chatgpt("a1").await.unwrap();
        assert_eq!(code.user_code, "ABCD-1234");
        assert!(
            code.verification_url
                .starts_with("https://auth.openai.com/")
        );
        assert_eq!(status(&t).0, "pending");
        t.fake.complete_login("eric@example.com", true);
        until(|| status(&t).0 == "ready").await;
        // 退出后会话阻塞，账号为 logged_out。
        let s =
            t.fx.store
                .create_backend_session(&NewSession {
                    instance: &t.fx.id,
                    role: "main",
                    parent: None,
                    backend: "codex",
                    version: V,
                    account: Some("a1"),
                    identity: None,
                    cwd: WORKSPACE,
                    epoch: t.fx.epoch,
                    instructions_sha: None,
                    handoff_summary: None,
                })
                .unwrap();
        t.hub.logout("a1").await.unwrap();
        assert_eq!(status(&t).0, "logged_out");
        assert_eq!(t.fx.store.backend_session(s.id).unwrap().status, "blocked");
    }

    #[tokio::test]
    async fn api_key_login_checks_connection_before_reading_key() {
        use crate::config::{ModelConnection, ProviderKind};
        let t = setup();
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let keyfile = t.fx.dir.path().join("key");
        std::fs::write(&keyfile, "sk-test-synthetic").unwrap();
        let mut m = ModelConnection {
            name: "oa".into(),
            models: vec![],
            kind: ProviderKind::Openai,
            base_url: Some("https://proxy.example/v1".into()),
            api_key_env: None,
            api_key_file: Some(t.fx.dir.path().join("missing")),
            http_proxy: None,
            context_tokens: 1,
            max_output_tokens: 1,
            bash_tool_models: vec![],
            bash_text_models: vec![],
            media: Default::default(),
            media_limits: Default::default(),
            max_request_attachments: None,
            max_request_attachment_bytes: None,
        };
        let e = t.hub.login_api_key("a1", &m).await.unwrap_err();
        assert!(e.contains("自定义地址"), "{e}");
        assert!(t.fake.calls("account/login/start").is_empty());
        m.base_url = None;
        m.api_key_file = Some(keyfile);
        t.hub.login_api_key("a1", &m).await.unwrap();
        assert_eq!(status(&t).0, "ready");
        assert_eq!(
            t.fake.calls("account/login/start")[0]["apiKey"],
            "sk-test-synthetic"
        );
    }

    fn session(t: &T) -> i64 {
        t.fx.store
            .create_backend_session(&NewSession {
                instance: &t.fx.id,
                role: "main",
                parent: None,
                backend: "codex",
                version: V,
                account: Some("a1"),
                identity: None,
                cwd: WORKSPACE,
                epoch: t.fx.epoch,
                instructions_sha: None,
                handoff_summary: None,
            })
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn concurrent_main_and_sub_sessions_register_the_same_environment_once() {
        let t = setup();
        t.fake.log_in("e@example.com");
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let bind = || t.hub.env(&t.fx.id, t.fx.epoch, "a1");
        let (main, sub) = tokio::join!(bind(), bind());
        assert!(Arc::ptr_eq(&main.unwrap().0, &sub.unwrap().0));
        assert_eq!(t.fake.calls("environment/add").len(), 1);
        assert_eq!(t.fake.calls("environment/info").len(), 1);
        t.hub.shutdown().await;
    }

    #[tokio::test]
    async fn environment_is_checked_registered_and_reused() {
        let t = setup();
        t.fake.log_in("e@example.com");
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let (b, _) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        assert_eq!(b.env.id, env_id(&t.fx.id, t.fx.epoch));
        assert_eq!(b.env.cwd, "/workspace");
        let (url, token) = t.fake.environment(&b.env.id).unwrap();
        assert_eq!(url, b.relay().url());
        assert_eq!(token, b.relay().token());
        assert_eq!(
            t.sup.execs.lock().unwrap()[0],
            ["/opt/agent-os/bin/codex-exec-server", "--version"]
        );
        // 同一代次复用，不再注册。
        let (b2, _) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        assert!(Arc::ptr_eq(&b, &b2));
        assert_eq!(t.fake.calls("environment/add").len(), 1);
        // 新代次：新环境 ID，旧中继撤销。
        let (b3, _) = t.hub.env(&t.fx.id, t.fx.epoch + 1, "a1").await.unwrap();
        assert_ne!(b3.env.id, b.env.id);
        assert!(b.relay().revoked());
        t.hub.revoke(&t.fx.id).await;
        assert!(b3.relay().revoked());
    }

    #[tokio::test]
    async fn exiting_main_preserves_same_epoch_subs_and_never_retires_new_epoch() {
        let t = setup();
        t.fake.log_in("e@example.com");
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let (old, _) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        let sub = |epoch| {
            t.fx.store
                .create_backend_session(&NewSession {
                    instance: &t.fx.id,
                    role: "sub",
                    parent: None,
                    backend: "codex",
                    version: V,
                    account: Some("a1"),
                    identity: None,
                    cwd: WORKSPACE,
                    epoch,
                    instructions_sha: None,
                    handoff_summary: None,
                })
                .unwrap()
        };
        let first = sub(t.fx.epoch);
        // Fixture 正以 native 主后端运行。模拟旧 Codex 主循环在交接后收尾。
        t.hub.retire_epoch(&t.fx.id, t.fx.epoch).await;
        assert!(!old.relay().revoked());
        assert_eq!(t.fx.store.backend_session(first.id).unwrap().status, "idle");
        let (same, _) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        assert!(Arc::ptr_eq(&old, &same));
        assert_eq!(t.fake.calls("environment/add").len(), 1);

        let (epoch, _) = t.fx.store.begin_boot(&t.fx.id).unwrap();
        t.fx.store.finish_boot(&t.fx.id, epoch, json!({})).unwrap();
        let next_sub = sub(epoch);
        let (next, _) = t.hub.env(&t.fx.id, epoch, "a1").await.unwrap();
        // 上一代迟到的退出不能撤销新一代中继，也不能脱离新一代子会话。
        t.hub.retire_epoch(&t.fx.id, t.fx.epoch).await;
        assert!(old.relay().revoked());
        assert!(!next.relay().revoked());
        assert_eq!(
            t.fx.store.backend_session(first.id).unwrap().status,
            "detached"
        );
        assert_eq!(
            t.fx.store.backend_session(next_sub.id).unwrap().status,
            "idle"
        );

        t.fx.store.set_state(&t.fx.id, "stopped", None).unwrap();
        // 已没有旧主循环来收尾，巡检仍能回收原生主后端退出后的共享中继。
        t.hub.reap_retired_envs().await;
        assert!(next.relay().revoked());
        assert_eq!(
            t.fx.store.backend_session(next_sub.id).unwrap().status,
            "detached"
        );
    }

    #[tokio::test]
    async fn exec_version_mismatch_refuses_the_environment() {
        let t = setup();
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        *t.sup.exec_version.lock().unwrap() = Some("codex-cli 0.170.0".into());
        let e = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.err().unwrap();
        assert!(e.contains("0.170.0"), "{e}");
        assert!(t.fake.calls("environment/add").is_empty());
    }

    #[tokio::test]
    async fn crash_blocks_sessions_restarts_and_reselects_the_thread() {
        let t = setup();
        t.fake.log_in("e@example.com");
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let s = session(&t);
        let (b, c) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        let sel = binding::bind_thread(&c, &b.env, None, "说明", false)
            .await
            .unwrap();
        let thread = sel.thread().to_string();
        assert!(matches!(sel, binding::Selected::Started(_)));
        assert_eq!(t.fake.thread_instructions(&thread).unwrap(), "说明");
        assert_eq!(t.fake.thread_memory_mode(&thread).unwrap(), "disabled");

        t.fake.crash();
        until(|| t.fx.store.backend_session(s).unwrap().status == "blocked").await;
        until(|| t.fake.spawns() == 2 && t.hub.conn("a1").is_ok()).await;
        until(|| status(&t).0 == "ready").await;

        // 新连接上重新注册环境，线程恢复并选回唯一环境。
        let (b2, c2) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        assert!(Arc::ptr_eq(&b, &b2));
        assert!(!Arc::ptr_eq(&c, &c2));
        assert_eq!(t.fake.calls("environment/add").len(), 2);
        let sel = binding::bind_thread(&c2, &b2.env, Some(&thread), "说明", false)
            .await
            .unwrap();
        assert_eq!(sel, binding::Selected::Resumed(thread.clone()));
        assert_eq!(t.fake.calls("thread/resume").len(), 1);
        assert_eq!(t.fake.calls("thread/settings/update").len(), 1);
    }

    #[tokio::test]
    async fn busy_thread_is_not_reselected_and_bad_environment_fails_verification() {
        let t = setup();
        t.fake.log_in("e@example.com");
        t.hub.ensure_account("a1");
        t.hub.wait_conn("a1", Duration::from_secs(2)).await.unwrap();
        let (b, c) = t.hub.env(&t.fx.id, t.fx.epoch, "a1").await.unwrap();
        let thread = binding::start_thread(&c, &b.env, "x").await.unwrap();
        t.fake.push_reply(Reply::Hold);
        c.request(
            "turn/start",
            proto::turn_start(&thread, "i:r1", "hi", &b.env.id, &b.env.cwd),
        )
        .await
        .unwrap();
        assert_eq!(
            binding::reselect(&c, &b.env, &thread, "x", false).await,
            Err(binding::BindError::Busy)
        );
        assert!(t.fake.finish(&thread, Reply::Answer("好".into())));
        binding::reselect(&c, &b.env, &thread, "x", false)
            .await
            .unwrap();

        // 线程选的环境与登记不一致时核对失败。
        let other = Env {
            id: "x-e9".into(),
            cwd: WORKSPACE.into(),
        };
        assert!(binding::verify(&c, &other, &thread).await.is_err());
        // 环境断开时核对失败。
        t.fake.disconnect_env(&b.env.id);
        let e = binding::verify(&c, &b.env, &thread).await.unwrap_err();
        assert!(e.contains("disconnected"), "{e}");
    }
}
