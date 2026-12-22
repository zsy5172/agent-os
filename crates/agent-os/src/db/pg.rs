//! PostgreSQL 后端。连接由 `tokio-postgres` 驱动：连接任务跑在专用线程的单线程
//! 运行时上，调用方用 `futures::executor::block_on` 等待结果，所以接口保持同步，
//! 调用线程不需要 Tokio 运行时。见 `docs/implementation/storage.md`。

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::error::Error as StdError;
use std::future::Future;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::{BufMut, BytesMut};
use futures::executor::block_on;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, NoTls, Statement};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::{DbError, Result, Target, Value, translate};

/// 咨询锁的第一个键（ASCII "agos"）。第二个键是 schema 名的 `hashtext`。
const LOCK_CLASS: i32 = 1634100079;
/// 语句缓存上限。存储层的语句是固定文本，正常用不到这么多。
const STMT_CACHE: usize = 512;
/// 服务器端 `statement_timeout` 的默认值，见“超时与断线探测”。
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// 客户端在服务器端语句超时之外多等的时间。服务器取消语句后错误要能传回来。
const DEADLINE_MARGIN: Duration = Duration::from_secs(5);
/// 重连失败后这段时间内的语句直接报错，不再逐个等连接超时。
const RECONNECT_PAUSE: Duration = Duration::from_secs(5);
/// 结束自己的旧会话后，重新取得咨询锁最多等这么久。
const TAKEOVER_WAIT: Duration = Duration::from_secs(5);

/// 打开 PostgreSQL 所需的全部设置。密码已从环境变量或文件读入，
/// `Debug` 不输出密码。
#[derive(Clone)]
pub struct PgSettings {
    config: tokio_postgres::Config,
    tls: Option<MakeRustlsConnect>,
    pub schema: String,
    describe: String,
    statement_timeout: Duration,
}

impl std::fmt::Debug for PgSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgSettings")
            .field("server", &self.describe)
            .field("schema", &self.schema)
            .field("tls", &self.tls.is_some())
            .finish()
    }
}

/// 连接地址中 `sslmode` 的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ssl {
    Disable,
    Verify,
}

/// 拆出 `sslmode`，拒绝地址里的密码和 `options`。返回去掉 `sslmode` 的地址。
fn split_url(url: &str) -> anyhow::Result<(String, Option<Ssl>)> {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let mut keep = Vec::new();
    let mut ssl = None;
    for kv in query.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "sslmode" => {
                ssl = Some(match v {
                    "disable" => Ssl::Disable,
                    "require" | "verify-full" => Ssl::Verify,
                    other => bail!(
                        "sslmode 只能是 disable、require 或 verify-full（两者都校验证书和主机名）: {other}"
                    ),
                })
            }
            "password" => bail!("连接地址不能包含密码，请用 password_env 或 password_file"),
            "options" => bail!("连接地址不能包含 options，schema 用 [database] 的 schema 设置"),
            _ => keep.push(kv),
        }
    }
    let rest = if keep.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", keep.join("&"))
    };
    Ok((rest, ssl))
}

impl PgSettings {
    /// 只检查地址格式与密码位置，不读取密码和证书。配置解析时调用。
    pub fn check_url(url: &str) -> anyhow::Result<()> {
        let (rest, _) = split_url(url)?;
        let cfg: tokio_postgres::Config = rest
            .parse()
            .map_err(|e| anyhow::anyhow!("PostgreSQL 连接地址无效: {e}"))?;
        if cfg.get_password().is_some() {
            bail!("连接地址不能包含密码，请用 password_env 或 password_file");
        }
        if cfg.get_user().is_none() {
            bail!("PostgreSQL 连接地址缺少用户名");
        }
        Ok(())
    }

    pub fn new(
        url: &str,
        schema: &str,
        password: Option<String>,
        ca_file: Option<&Path>,
        connect_timeout: Duration,
    ) -> anyhow::Result<Self> {
        Self::check_url(url)?;
        // 配置解析时已校验过；这里再查一次，schema 名会拼进 `CREATE SCHEMA` 和
        // `search_path`，不能依赖每个调用方都先走过配置解析。
        if schema.is_empty()
            || schema.len() > 63
            || !schema
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        {
            bail!("PostgreSQL schema 名只能由小写字母、数字和下划线组成，最长 63 个字符：{schema}");
        }
        let (rest, ssl) = split_url(url)?;
        let mut config: tokio_postgres::Config = rest
            .parse()
            .map_err(|e| anyhow::anyhow!("PostgreSQL 连接地址无效: {e}"))?;
        if let Some(p) = password {
            config.password(p);
        }
        config.application_name("agent-os");
        config.connect_timeout(connect_timeout);
        // 断线要尽快发现：持有咨询锁的就是这条连接（见“多进程保护”），语句等待期间
        // Store 的连接锁也一直被持有（见“超时与断线探测”）。Unix socket 不使用这些设置。
        config.keepalives(true);
        config.keepalives_idle(Duration::from_secs(15));
        config.keepalives_interval(Duration::from_secs(5));
        config.keepalives_retries(3);
        config.tcp_user_timeout(Duration::from_secs(30));
        let unix_only = !config.get_hosts().is_empty()
            && config
                .get_hosts()
                .iter()
                .all(|h| matches!(h, Host::Unix(_)));
        let ssl = ssl.unwrap_or(if unix_only { Ssl::Disable } else { Ssl::Verify });
        let tls = match ssl {
            Ssl::Disable => {
                config.ssl_mode(SslMode::Disable);
                None
            }
            Ssl::Verify => {
                config.ssl_mode(SslMode::Require);
                Some(MakeRustlsConnect::new(client_tls(ca_file)?))
            }
        };
        let host = config
            .get_hosts()
            .first()
            .map(|h| match h {
                Host::Tcp(s) => s.clone(),
                Host::Unix(p) => p.display().to_string(),
            })
            .unwrap_or_default();
        let port = config.get_ports().first().copied().unwrap_or(5432);
        let describe = format!(
            "{host}:{port}/{}",
            config
                .get_dbname()
                .unwrap_or(config.get_user().unwrap_or(""))
        );
        let mut s = Self {
            config,
            tls,
            schema: schema.to_string(),
            describe,
            statement_timeout: DEFAULT_STATEMENT_TIMEOUT,
        };
        s.set_options();
        Ok(s)
    }

    /// 服务器端语句超时（`statement_timeout`）。客户端每次往返最多等这个时间再加 5 秒。
    pub fn with_statement_timeout(mut self, d: Duration) -> Self {
        self.statement_timeout = d.max(Duration::from_millis(1));
        self.set_options();
        self
    }

    fn set_options(&mut self) {
        self.config.options(format!(
            "-c search_path={} -c statement_timeout={}",
            self.schema,
            self.statement_timeout.as_millis()
        ));
    }

    /// 客户端等一次往返的上限。
    fn deadline(&self) -> Duration {
        self.statement_timeout + DEADLINE_MARGIN
    }

    pub fn describe(&self) -> &str {
        &self.describe
    }
}

fn client_tls(ca_file: Option<&Path>) -> anyhow::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        Some(p) => {
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(p)
                .with_context(|| format!("无法读取 CA 文件 {}", p.display()))?
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("CA 文件格式错误 {}", p.display()))?;
            if certs.is_empty() {
                bail!("CA 文件中没有证书: {}", p.display());
            }
            for c in certs {
                roots.add(c)?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    Ok(
        rustls::ClientConfig::builder_with_provider(crate::tls::provider())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// 在当前运行时建立连接，连接任务交给 `tokio::spawn`。
async fn connect_here(
    s: &PgSettings,
) -> std::result::Result<(Client, tokio::task::JoinHandle<()>), tokio_postgres::Error> {
    fn spawn<F>(conn: F) -> tokio::task::JoinHandle<()>
    where
        F: Future<Output = std::result::Result<(), tokio_postgres::Error>> + Send + 'static,
    {
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::warn!("PostgreSQL 连接断开：{e}");
            }
        })
    }
    match &s.tls {
        Some(t) => {
            let (c, conn) = s.config.connect(t.clone()).await?;
            Ok((c, spawn(conn)))
        }
        None => {
            let (c, conn) = s.config.connect(NoTls).await?;
            Ok((c, spawn(conn)))
        }
    }
}

/// 错误及其原因，例如 TLS 握手失败的具体原因。
fn chain(e: &dyn StdError) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let s = c.to_string();
        if !out.contains(&s) {
            out.push_str(": ");
            out.push_str(&s);
        }
        cur = c.source();
    }
    out
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// 计时线程的运行时：客户端等待期限在这里计时，调用方不需要自己的 Tokio 运行时。
fn timer() -> Option<&'static tokio::runtime::Handle> {
    static TIMER: OnceLock<Option<tokio::runtime::Handle>> = OnceLock::new();
    TIMER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("agent-os-pg-timer".into())
                .spawn(move || match runtime() {
                    Ok(rt) => {
                        let _ = tx.send(Some(rt.handle().clone()));
                        rt.block_on(std::future::pending::<()>());
                    }
                    Err(e) => {
                        tracing::error!("无法创建 PostgreSQL 计时线程的运行时：{e}");
                        let _ = tx.send(None);
                    }
                })
                .ok()?;
            rx.recv().ok().flatten()
        })
        .as_ref()
}

/// 等一个 future，最多等 `limit`。到期返回 `None`，future 被丢弃。计时线程不可用时
/// 不设期限（只在创建线程失败时发生，已记录错误）。
fn wait<T>(fut: impl Future<Output = T>, limit: Option<Duration>) -> Option<T> {
    use futures::future::{Either, select};
    let (Some(limit), Some(h)) = (limit, timer()) else {
        return Some(block_on(fut));
    };
    let sleep = h.spawn(async move { tokio::time::sleep(limit).await });
    let stop = sleep.abort_handle();
    let fut = std::pin::pin!(fut);
    match block_on(select(fut, sleep)) {
        Either::Left((v, _)) => {
            stop.abort();
            Some(v)
        }
        Either::Right((Ok(()), _)) => None,
        Either::Right((Err(_), fut)) => Some(block_on(fut)),
    }
}

/// 一条新连接：客户端和结束连接任务的句柄。
type Connected = (Client, tokio::task::AbortHandle);

/// 建立一条连接：专用线程跑连接任务，直到客户端被丢弃、连接断开或任务被结束。
/// 最多等连接超时再加 5 秒（TLS 握手和认证不在 `connect_timeout` 之内）。
fn connect(s: &PgSettings) -> Result<Connected> {
    let (tx, rx) = std::sync::mpsc::channel();
    let limit = s
        .config
        .get_connect_timeout()
        .copied()
        .unwrap_or(Duration::from_secs(10))
        + DEADLINE_MARGIN;
    let s = s.clone();
    std::thread::Builder::new()
        .name("agent-os-pg".into())
        .spawn(move || {
            let rt = match runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(DbError::Other(format!("无法创建运行时: {e}"))));
                    return;
                }
            };
            rt.block_on(async move {
                match connect_here(&s).await {
                    Ok((client, task)) => {
                        let _ = tx.send(Ok((client, task.abort_handle())));
                        let _ = task.await;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(DbError::Other(format!(
                            "无法连接 PostgreSQL {}: {}",
                            s.describe,
                            chain(&e)
                        ))));
                    }
                }
            });
        })
        .map_err(|e| DbError::Other(format!("无法创建连接线程: {e}")))?;
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(DbError::Other(format!(
            "连接 PostgreSQL 超过 {} 秒没有完成",
            limit.as_secs()
        ))),
        Err(_) => Err(DbError::Other("PostgreSQL 连接线程意外退出".into())),
    }
}

pub struct PgConn {
    settings: PgSettings,
    client: RefCell<Option<Client>>,
    /// 结束当前连接任务的句柄。等待超时时用它丢弃连接，不需要可变借用客户端。
    task: RefCell<Option<tokio::task::AbortHandle>>,
    /// 当前连接已被丢弃（等待超时）。连接任务结束前 `is_closed` 可能还是假。
    dead: Cell<bool>,
    /// 当前连接在服务器上的进程号。重连时用来认出自己的旧会话。
    pid: Cell<Option<i32>>,
    /// 上一次重连失败的时间。
    connect_failed_at: Cell<Option<Instant>>,
    /// 迁移期间不设客户端等待期限。
    no_deadline: Cell<bool>,
    stmts: RefCell<HashMap<String, Statement>>,
    in_tx: Cell<bool>,
    /// 事务内有语句失败。PostgreSQL 此时整个事务已作废，提交改为回滚并报错。
    tx_failed: Cell<bool>,
    /// 这条连接持有本 schema 的咨询锁：重连后先重新加锁再执行语句。
    locked: Cell<bool>,
}

impl PgConn {
    pub fn open(s: &PgSettings) -> anyhow::Result<Self> {
        let (client, task) = connect(s)?;
        let conn = Self {
            settings: s.clone(),
            client: RefCell::new(Some(client)),
            task: RefCell::new(Some(task)),
            dead: Cell::new(false),
            pid: Cell::new(None),
            connect_failed_at: Cell::new(None),
            no_deadline: Cell::new(false),
            stmts: RefCell::new(HashMap::new()),
            in_tx: Cell::new(false),
            tx_failed: Cell::new(false),
            locked: Cell::new(false),
        };
        {
            let guard = conn.client.borrow();
            let pid = conn.wait_db(backend_pid(guard.as_ref().expect("connected")))?;
            conn.pid.set(Some(pid));
        }
        // 服务进程（先取得了 `DbLock`）里，咨询锁从锁连接移到这条业务连接上，读写和
        // 锁在同一个会话里：锁丢了，这条连接也就断了，不会在锁被别人取得后继续写。
        if let Some(release) = take_handover(s) {
            let (tx, rx) = std::sync::mpsc::channel();
            if release.send(tx).is_ok() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            let got = {
                let guard = conn.client.borrow();
                conn.wait_db(try_lock(guard.as_ref().expect("connected"), s))?
            };
            if !got {
                bail!(
                    "PostgreSQL {} 的 schema {} 已被另一个 agent-os 使用",
                    s.describe,
                    s.schema
                );
            }
            conn.locked.set(true);
        }
        let exists = !conn
            .query(
                "SELECT 1 FROM pg_namespace WHERE nspname = ?1",
                &[Value::Text(s.schema.clone())],
            )?
            .is_empty();
        if !exists {
            conn.batch(&format!("CREATE SCHEMA {}", s.schema))
                .with_context(|| format!("无法创建 schema {}", s.schema))?;
        }
        Ok(conn)
    }

    /// 等一次往返，最多等 `statement_timeout + 5` 秒。到期丢弃当前连接并返回错误。
    fn wait_db<T, E: Into<DbError>>(
        &self,
        fut: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T> {
        let limit = (!self.no_deadline.get()).then(|| self.settings.deadline());
        match wait(fut, limit) {
            Some(r) => r.map_err(Into::into),
            None => {
                self.discard();
                let secs = self.settings.deadline().as_secs();
                tracing::warn!(
                    "等待 PostgreSQL {} 超过 {secs} 秒，丢弃这条连接",
                    self.settings.describe
                );
                Err(DbError::Other(format!(
                    "等待 PostgreSQL 超过 {secs} 秒，连接已丢弃"
                )))
            }
        }
    }

    /// 丢弃当前连接：结束连接任务，下一条语句（事务外）重连。可以在借用客户端时调用。
    fn discard(&self) {
        self.dead.set(true);
        if let Some(t) = self.task.borrow().as_ref() {
            t.abort();
        }
    }

    fn alive(&self) -> bool {
        !self.dead.get()
            && self
                .client
                .borrow()
                .as_ref()
                .is_some_and(|c| !c.is_closed())
    }

    fn client(&self) -> Result<Ref<'_, Client>> {
        if !self.alive() {
            if self.in_tx.get() {
                return Err(DbError::Other("与 PostgreSQL 的连接在事务中断开".into()));
            }
            self.discard();
            self.stmts.borrow_mut().clear();
            *self.client.borrow_mut() = None;
            *self.task.borrow_mut() = None;
            if self
                .connect_failed_at
                .get()
                .is_some_and(|t| t.elapsed() < RECONNECT_PAUSE)
            {
                return Err(DbError::Other(format!(
                    "PostgreSQL {} 暂时不可用：刚才重连失败，{} 秒内不再重试",
                    self.settings.describe,
                    RECONNECT_PAUSE.as_secs()
                )));
            }
            let (c, task) = match connect(&self.settings) {
                Ok(v) => v,
                Err(e) => {
                    self.connect_failed_at.set(Some(Instant::now()));
                    return Err(e);
                }
            };
            *self.task.borrow_mut() = Some(task);
            self.dead.set(false);
            let ready = self.wait_db(backend_pid(&c)).and_then(|pid| {
                let old = self.pid.replace(Some(pid));
                if self.locked.get() {
                    self.relock(&c, old)?;
                }
                Ok(())
            });
            if let Err(e) = ready {
                self.discard();
                self.connect_failed_at.set(Some(Instant::now()));
                return Err(e);
            }
            self.connect_failed_at.set(None);
            tracing::info!("已重新连接 PostgreSQL {}", self.settings.describe);
            *self.client.borrow_mut() = Some(c);
        }
        Ok(Ref::map(self.client.borrow(), |c| {
            c.as_ref().expect("connected")
        }))
    }

    /// 在新连接上重新取得咨询锁。锁仍被本服务上一条连接的服务器会话持有（服务器还没
    /// 发现断线）时，结束那个会话再取。锁被别的进程持有时退出服务：新连接上除查锁和
    /// 结束旧会话外没有执行过任何语句。
    fn relock(&self, c: &Client, old: Option<i32>) -> Result<()> {
        let s = &self.settings;
        if self.wait_db(try_lock(c, s))? {
            return Ok(());
        }
        let holder = self.wait_db(lock_holder(c, s))?;
        if let Some(pid) = old.filter(|p| holder == Some(*p)) {
            tracing::warn!(
                "PostgreSQL {} 的咨询锁仍由本服务断开的旧会话（进程 {pid}）持有，结束它后重新加锁",
                s.describe
            );
            if self.wait_db(terminate(c, pid))? {
                let until = Instant::now() + TAKEOVER_WAIT;
                while Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(200));
                    if self.wait_db(try_lock(c, s))? {
                        return Ok(());
                    }
                }
            }
        }
        tracing::error!(
            "PostgreSQL {} 的 schema {} 已被另一个 agent-os 使用，本服务退出",
            s.describe,
            s.schema
        );
        std::process::exit(1);
    }

    fn statement(&self, client: &Client, sql: &str) -> Result<Statement> {
        if let Some(s) = self.stmts.borrow().get(sql) {
            return Ok(s.clone());
        }
        let text = translate::to_postgres(sql).map_err(|e| DbError::Other(e.to_string()))?;
        let st = self.wait_db(client.prepare(&text))?;
        let mut m = self.stmts.borrow_mut();
        if m.len() >= STMT_CACHE {
            m.clear();
        }
        m.insert(sql.to_string(), st.clone());
        Ok(st)
    }

    fn track<T>(&self, r: Result<T>) -> Result<T> {
        if r.is_err() && self.in_tx.get() {
            self.tx_failed.set(true);
        }
        r
    }

    pub fn execute(&self, sql: &str, p: &[Value]) -> Result<usize> {
        let r = (|| {
            let client = self.client()?;
            let st = self.statement(&client, sql)?;
            let params: Vec<&(dyn ToSql + Sync)> =
                p.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
            Ok(self.wait_db(client.execute(&st, &params))? as usize)
        })();
        self.track(r)
    }

    pub fn query(&self, sql: &str, p: &[Value]) -> Result<Vec<Vec<Value>>> {
        let r = (|| {
            let client = self.client()?;
            let st = self.statement(&client, sql)?;
            let params: Vec<&(dyn ToSql + Sync)> =
                p.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
            let rows = self.wait_db(client.query(&st, &params))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut v = Vec::with_capacity(row.len());
                for i in 0..row.len() {
                    v.push(row.try_get::<_, Value>(i)?);
                }
                out.push(v);
            }
            Ok(out)
        })();
        self.track(r)
    }

    pub fn batch(&self, sql: &str) -> Result<()> {
        let r = (|| {
            let client = self.client()?;
            self.wait_db(client.batch_execute(sql))
        })();
        self.track(r)
    }

    pub fn begin(&self) -> Result<()> {
        self.batch("BEGIN")?;
        self.in_tx.set(true);
        self.tx_failed.set(false);
        Ok(())
    }

    pub fn end(&self, commit: bool) -> Result<()> {
        let failed = self.tx_failed.get();
        let sql = if commit && !failed {
            "COMMIT"
        } else {
            "ROLLBACK"
        };
        // 连接已断开或已丢弃时不重连：服务器已经回滚了这个事务（或会在发现断线时回滚）。
        let res = if self.alive() {
            let client = self.client.borrow();
            self.wait_db(client.as_ref().expect("connected").batch_execute(sql))
        } else {
            Err(DbError::Other("与 PostgreSQL 的连接在事务中断开".into()))
        };
        self.in_tx.set(false);
        self.tx_failed.set(false);
        if commit && failed {
            return Err(DbError::Other("事务中有语句失败，已回滚".into()));
        }
        if !commit {
            return Ok(());
        }
        res
    }

    pub fn schema_version(&self) -> anyhow::Result<i64> {
        self.batch("CREATE TABLE IF NOT EXISTS agent_os_schema (version BIGINT NOT NULL)")?;
        let rows = self.query("SELECT version FROM agent_os_schema", &[])?;
        match rows.first().and_then(|r| r.first()) {
            Some(Value::Int(v)) => Ok(*v),
            _ => {
                self.execute("INSERT INTO agent_os_schema (version) VALUES (0)", &[])?;
                Ok(0)
            }
        }
    }

    /// 迁移可能锁表、改写整表：事务内关掉服务器端语句超时，也不设客户端等待期限。
    /// 链路断开仍由 TCP 层发现。
    pub fn apply_migration(&self, sql: &str, version: i64) -> anyhow::Result<()> {
        self.no_deadline.set(true);
        let res = (|| {
            self.begin()?;
            self.batch("SET LOCAL statement_timeout = 0")?;
            self.batch(sql)?;
            self.execute(
                "UPDATE agent_os_schema SET version = ?1",
                &[Value::Int(version)],
            )?;
            self.end(true)
        })();
        self.no_deadline.set(false);
        if let Err(e) = res {
            if self.in_tx.get() {
                let _ = self.end(false);
            }
            return Err(e).with_context(|| format!("数据库迁移到版本 {version} 失败"));
        }
        // 表结构变了，丢掉按旧结构准备的语句。
        self.stmts.borrow_mut().clear();
        Ok(())
    }
}

// ---- 类型适配：参数按 PostgreSQL 推断出的类型编码 ----

type BoxError = Box<dyn StdError + Sync + Send>;

impl ToSql for Value {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxError> {
        match self {
            Value::Null => Ok(IsNull::Yes),
            Value::Int(i) => match *ty {
                Type::INT8 => i.to_sql(ty, out),
                Type::INT4 => i32::try_from(*i)?.to_sql(ty, out),
                Type::INT2 => i16::try_from(*i)?.to_sql(ty, out),
                Type::FLOAT8 => (*i as f64).to_sql(ty, out),
                Type::FLOAT4 => (*i as f32).to_sql(ty, out),
                Type::BOOL => (*i != 0).to_sql(ty, out),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                    i.to_string().as_str().to_sql(ty, out)
                }
                _ => Err(format!("不能把整数作为 {ty} 传入").into()),
            },
            Value::Real(f) => match *ty {
                Type::FLOAT8 => f.to_sql(ty, out),
                Type::FLOAT4 => (*f as f32).to_sql(ty, out),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                    f.to_string().as_str().to_sql(ty, out)
                }
                _ => Err(format!("不能把浮点数作为 {ty} 传入").into()),
            },
            Value::Text(s) => match *ty {
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                    s.as_str().to_sql(ty, out)
                }
                Type::JSON => {
                    out.put_slice(s.as_bytes());
                    Ok(IsNull::No)
                }
                Type::JSONB => {
                    out.put_u8(1);
                    out.put_slice(s.as_bytes());
                    Ok(IsNull::No)
                }
                Type::BYTEA => s.as_bytes().to_sql(ty, out),
                _ => Err(format!("不能把文本作为 {ty} 传入").into()),
            },
            Value::Blob(b) => match *ty {
                Type::BYTEA => b.as_slice().to_sql(ty, out),
                _ => Err(format!("不能把字节作为 {ty} 传入").into()),
            },
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

impl<'a> FromSql<'a> for Value {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, BoxError> {
        Ok(match *ty {
            Type::INT8 => Value::Int(i64::from_sql(ty, raw)?),
            Type::INT4 => Value::Int(i32::from_sql(ty, raw)?.into()),
            Type::INT2 => Value::Int(i16::from_sql(ty, raw)?.into()),
            Type::OID => Value::Int(u32::from_sql(ty, raw)?.into()),
            Type::BOOL => Value::Int(bool::from_sql(ty, raw)?.into()),
            Type::FLOAT8 => Value::Real(f64::from_sql(ty, raw)?),
            Type::FLOAT4 => Value::Real(f32::from_sql(ty, raw)?.into()),
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN => {
                Value::Text(String::from_sql(ty, raw)?)
            }
            Type::JSON => Value::Text(std::str::from_utf8(raw)?.to_string()),
            Type::JSONB => {
                Value::Text(std::str::from_utf8(raw.get(1..).unwrap_or(&[]))?.to_string())
            }
            Type::BYTEA => Value::Blob(raw.to_vec()),
            _ => return Err(format!("不支持读取类型 {ty}").into()),
        })
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, BoxError> {
        Ok(Value::Null)
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

// ---- 多进程保护 ----

/// 持有数据库锁。丢弃时释放。
pub struct DbLock {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    key: String,
}

impl Drop for DbLock {
    fn drop(&mut self) {
        if let Some(m) = HANDOVER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            m.remove(&self.key);
        }
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

enum LockError {
    Held,
    Db(String),
}

/// 在这条连接上尝试取得本 schema 的咨询锁。
async fn try_lock(client: &Client, s: &PgSettings) -> Result<bool> {
    let row = client
        .query_one(
            "SELECT pg_try_advisory_lock($1::int4, hashtext($2::text))",
            &[&LOCK_CLASS, &s.schema],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// 这条连接在服务器上的进程号。
async fn backend_pid(client: &Client) -> std::result::Result<i32, tokio_postgres::Error> {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .try_get(0)
}

/// 本 schema 咨询锁的持有者进程号。
async fn lock_holder(
    client: &Client,
    s: &PgSettings,
) -> std::result::Result<Option<i32>, tokio_postgres::Error> {
    let row = client
        .query_opt(
            "SELECT pid FROM pg_locks
             WHERE locktype = 'advisory' AND granted AND objsubid = 2
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
               AND classid = $1::int4::oid AND objid = hashtext($2::text)::oid
             LIMIT 1",
            &[&LOCK_CLASS, &s.schema],
        )
        .await?;
    row.map(|r| r.try_get(0)).transpose()
}

/// 结束服务器上的一个会话（只用于本服务自己断开的旧会话）。
async fn terminate(client: &Client, pid: i32) -> std::result::Result<bool, tokio_postgres::Error> {
    client
        .query_one("SELECT pg_terminate_backend($1::int4)", &[&pid])
        .await?
        .try_get(0)
}

type Release = tokio::sync::mpsc::UnboundedSender<std::sync::mpsc::Sender<()>>;

/// 已取得 `DbLock`、等业务连接接手的 schema（键为地址加 schema 名）。
static HANDOVER: std::sync::Mutex<Option<HashMap<String, Release>>> = std::sync::Mutex::new(None);

fn handover_key(s: &PgSettings) -> String {
    format!("{}/{}", s.describe, s.schema)
}

fn take_handover(s: &PgSettings) -> Option<Release> {
    HANDOVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()?
        .remove(&handover_key(s))
}

async fn take_lock(
    s: &PgSettings,
) -> std::result::Result<(Client, tokio::task::JoinHandle<()>), LockError> {
    let (client, task) = connect_here(s)
        .await
        .map_err(|e| LockError::Db(format!("无法连接 PostgreSQL {}: {}", s.describe, chain(&e))))?;
    let ok = try_lock(&client, s)
        .await
        .map_err(|e| LockError::Db(format!("无法取得数据库锁: {e}")))?;
    if !ok {
        return Err(LockError::Held);
    }
    Ok((client, task))
}

/// 使用 PostgreSQL 时，先用一条单独的连接取得咨询锁，同一数据库的同一 schema 只允许
/// 一个服务写入。本进程随后打开的业务连接（[`PgConn::open`]）接手这把锁：锁连接释放，
/// 业务连接立即重新加锁，之后锁和读写在同一个会话里。接手之前锁连接断开就重连并重新
/// 加锁；锁已被别的进程取得时退出服务。SQLite 由数据目录锁负责，返回 `None`。
pub fn lock(target: &Target) -> anyhow::Result<Option<DbLock>> {
    let Target::Postgres(s) = target else {
        return Ok(None);
    };
    let s: PgSettings = (**s).clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<()>>();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, mut release_rx) =
        tokio::sync::mpsc::unbounded_channel::<std::sync::mpsc::Sender<()>>();
    let key = handover_key(&s);
    std::thread::Builder::new()
        .name("agent-os-pg-lock".into())
        .spawn(move || {
            let rt = match runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("无法创建运行时: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let mut ready = Some(ready_tx);
                let mut backoff = Duration::from_secs(1);
                loop {
                    match take_lock(&s).await {
                        Ok((client, task)) => {
                            if let Some(t) = ready.take() {
                                let _ = t.send(Ok(()));
                            }
                            backoff = Duration::from_secs(1);
                            tokio::select! {
                                _ = &mut stop_rx => return,
                                // 业务连接接手：释放锁，结束锁连接。
                                Some(done) = release_rx.recv() => {
                                    let _ = client
                                        .execute(
                                            "SELECT pg_advisory_unlock($1::int4, hashtext($2::text))",
                                            &[&LOCK_CLASS, &s.schema],
                                        )
                                        .await;
                                    drop(client);
                                    let _ = done.send(());
                                    return;
                                }
                                _ = task => tracing::error!(
                                    "持有数据库锁的连接断开，正在重连 PostgreSQL {}",
                                    s.describe
                                ),
                            }
                            drop(client);
                        }
                        Err(LockError::Held) => {
                            let msg = format!(
                                "PostgreSQL {} 的 schema {} 已被另一个 agent-os 使用",
                                s.describe, s.schema
                            );
                            if let Some(t) = ready.take() {
                                let _ = t.send(Err(anyhow::anyhow!(msg)));
                                return;
                            }
                            tracing::error!("{msg}，本服务退出");
                            std::process::exit(1);
                        }
                        Err(LockError::Db(e)) => {
                            if let Some(t) = ready.take() {
                                let _ = t.send(Err(anyhow::anyhow!(e)));
                                return;
                            }
                            tracing::warn!("{e}，{} 秒后重试", backoff.as_secs());
                            tokio::select! {
                                _ = &mut stop_rx => return,
                                _ = tokio::time::sleep(backoff) => {}
                            }
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                        }
                    }
                }
            });
        })?;
    ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("数据库锁线程意外退出"))??;
    HANDOVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(key.clone(), release_tx);
    Ok(Some(DbLock {
        stop: Some(stop_tx),
        key,
    }))
}
