//! PostgreSQL 后端。连接由 `tokio-postgres` 驱动：连接任务跑在专用线程的单线程
//! 运行时上，调用方用 `futures::executor::block_on` 等待结果，所以接口保持同步，
//! 调用线程不需要 Tokio 运行时。见 `docs/implementation/storage.md`。

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::error::Error as StdError;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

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

/// 打开 PostgreSQL 所需的全部设置。密码已从环境变量或文件读入，
/// `Debug` 不输出密码。
#[derive(Clone)]
pub struct PgSettings {
    config: tokio_postgres::Config,
    tls: Option<MakeRustlsConnect>,
    pub schema: String,
    describe: String,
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
        config.options(format!("-c search_path={schema}"));
        config.application_name("agent-os");
        config.connect_timeout(connect_timeout);
        config.keepalives(true);
        // 断线要尽快发现：持有咨询锁的就是这条连接（见“多进程保护”）。
        config.keepalives_idle(Duration::from_secs(30));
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
        Ok(Self {
            config,
            tls,
            schema: schema.to_string(),
            describe,
        })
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

/// 建立一条连接：专用线程跑连接任务，直到客户端被丢弃或连接断开。
fn connect(s: &PgSettings) -> Result<Client> {
    let (tx, rx) = std::sync::mpsc::channel();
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
                        let _ = tx.send(Ok(client));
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
    rx.recv()
        .map_err(|_| DbError::Other("PostgreSQL 连接线程意外退出".into()))?
}

pub struct PgConn {
    settings: PgSettings,
    client: RefCell<Option<Client>>,
    stmts: RefCell<HashMap<String, Statement>>,
    in_tx: Cell<bool>,
    /// 事务内有语句失败。PostgreSQL 此时整个事务已作废，提交改为回滚并报错。
    tx_failed: Cell<bool>,
    /// 这条连接持有本 schema 的咨询锁：重连后先重新加锁再执行语句。
    locked: Cell<bool>,
}

impl PgConn {
    pub fn open(s: &PgSettings) -> anyhow::Result<Self> {
        let conn = Self {
            settings: s.clone(),
            client: RefCell::new(Some(connect(s)?)),
            stmts: RefCell::new(HashMap::new()),
            in_tx: Cell::new(false),
            tx_failed: Cell::new(false),
            locked: Cell::new(false),
        };
        // 服务进程（先取得了 `DbLock`）里，咨询锁从锁连接移到这条业务连接上，读写和
        // 锁在同一个会话里：锁丢了，这条连接也就断了，不会在锁被别人取得后继续写。
        if let Some(release) = take_handover(s) {
            let (tx, rx) = std::sync::mpsc::channel();
            if release.send(tx).is_ok() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            let got = {
                let guard = conn.client.borrow();
                block_on(try_lock(guard.as_ref().expect("connected"), s))?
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

    fn client(&self) -> Result<Ref<'_, Client>> {
        let closed = self.client.borrow().as_ref().is_none_or(Client::is_closed);
        if closed {
            if self.in_tx.get() {
                return Err(DbError::Other("与 PostgreSQL 的连接在事务中断开".into()));
            }
            self.stmts.borrow_mut().clear();
            *self.client.borrow_mut() = None;
            let c = connect(&self.settings)?;
            if self.locked.get() {
                match block_on(try_lock(&c, &self.settings)) {
                    Ok(true) => {}
                    // 断线期间锁被另一个服务取得：本服务不能再写，立即退出。新连接上还
                    // 没有执行过任何语句。
                    Ok(false) => {
                        tracing::error!(
                            "PostgreSQL {} 的 schema {} 已被另一个 agent-os 使用，本服务退出",
                            self.settings.describe,
                            self.settings.schema
                        );
                        std::process::exit(1);
                    }
                    Err(e) => return Err(e),
                }
            }
            tracing::info!("已重新连接 PostgreSQL {}", self.settings.describe);
            *self.client.borrow_mut() = Some(c);
        }
        Ok(Ref::map(self.client.borrow(), |c| {
            c.as_ref().expect("connected")
        }))
    }

    fn statement(&self, client: &Client, sql: &str) -> Result<Statement> {
        if let Some(s) = self.stmts.borrow().get(sql) {
            return Ok(s.clone());
        }
        let text = translate::to_postgres(sql).map_err(|e| DbError::Other(e.to_string()))?;
        let st = block_on(client.prepare(&text))?;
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
            Ok(block_on(client.execute(&st, &params))? as usize)
        })();
        self.track(r)
    }

    pub fn query(&self, sql: &str, p: &[Value]) -> Result<Vec<Vec<Value>>> {
        let r = (|| {
            let client = self.client()?;
            let st = self.statement(&client, sql)?;
            let params: Vec<&(dyn ToSql + Sync)> =
                p.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
            let rows = block_on(client.query(&st, &params))?;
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
            Ok(block_on(client.batch_execute(sql))?)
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
        // 连接已断开时不重连：服务器已经回滚了这个事务。
        let alive = self
            .client
            .borrow()
            .as_ref()
            .is_some_and(|c| !c.is_closed());
        let res = if alive {
            let client = self.client.borrow();
            block_on(client.as_ref().expect("connected").batch_execute(sql)).map_err(DbError::from)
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

    pub fn apply_migration(&self, sql: &str, version: i64) -> anyhow::Result<()> {
        self.begin()?;
        let res = self
            .batch(sql)
            .and_then(|_| {
                self.execute(
                    "UPDATE agent_os_schema SET version = ?1",
                    &[Value::Int(version)],
                )
            })
            .and_then(|_| self.end(true));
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
