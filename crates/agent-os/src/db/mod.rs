//! 宿主数据库：默认本地 SQLite，可选远端 PostgreSQL。两种后端存同样的表，
//! 存储层只经过本模块的 [`Conn`]。见 `docs/implementation/storage.md`。

mod pg;
mod schema;
mod sqlite;
pub mod translate;

use std::path::{Path, PathBuf};

pub use pg::{DEFAULT_STATEMENT_TIMEOUT, DbLock, PgSettings, lock};

/// 一个参数或一列的值。布尔值存为 0 和 1。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Int(_) => "integer",
            Value::Real(_) => "real",
            Value::Text(_) => "text",
            Value::Blob(_) => "blob",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("query returned no rows")]
    NoRows,
    #[error("column {0} out of range")]
    Column(usize),
    #[error("column {idx}: cannot read {got} as {expected}")]
    Type {
        idx: usize,
        expected: &'static str,
        got: &'static str,
    },
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("PostgreSQL: {}", pg_message(.0))]
    Pg(#[from] tokio_postgres::Error),
    #[error("{0}")]
    Other(String),
}

impl DbError {
    /// 唯一约束冲突：SQLite 的唯一或主键约束，或 PostgreSQL 的 `23505`。
    pub fn is_unique_violation(&self) -> bool {
        match self {
            DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => {
                matches!(
                    e.extended_code.get(),
                    rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                        | rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                )
            }
            DbError::Pg(e) => e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION),
            _ => false,
        }
    }
}

/// 服务器返回的错误带上服务器的说明（例如“列不存在”），其他错误原样显示。
fn pg_message(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => format!("{} ({})", d.message(), d.code().code()),
        None => e.to_string(),
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

/// 把“没有行”转成 `None`，用法同 rusqlite 的 `OptionalExtension`。
pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(DbError::NoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---- 参数 ----

pub trait ToValue {
    fn to_value(&self) -> Value;
}

impl<T: ToValue + ?Sized> ToValue for &T {
    fn to_value(&self) -> Value {
        (**self).to_value()
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Value {
        match self {
            Some(v) => v.to_value(),
            None => Value::Null,
        }
    }
}

impl ToValue for Value {
    fn to_value(&self) -> Value {
        self.clone()
    }
}

impl ToValue for str {
    fn to_value(&self) -> Value {
        Value::Text(self.to_string())
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::Text(self.clone())
    }
}

impl ToValue for [u8] {
    fn to_value(&self) -> Value {
        Value::Blob(self.to_vec())
    }
}

impl ToValue for Vec<u8> {
    fn to_value(&self) -> Value {
        Value::Blob(self.clone())
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Int(i64::from(*self))
    }
}

impl ToValue for f64 {
    fn to_value(&self) -> Value {
        Value::Real(*self)
    }
}

macro_rules! int_to_value {
    ($($t:ty),*) => {$(
        impl ToValue for $t {
            fn to_value(&self) -> Value {
                Value::Int(*self as i64)
            }
        }
    )*};
}
int_to_value!(i64, i32, i16, i8, u32, u16, u8);

/// 语句参数：`params![..]`、`[a, b]` 形式的数组或空的 `()`。
pub trait Params {
    fn into_values(self) -> Vec<Value>;
}

impl Params for () {
    fn into_values(self) -> Vec<Value> {
        Vec::new()
    }
}

impl Params for Vec<Value> {
    fn into_values(self) -> Vec<Value> {
        self
    }
}

impl<T: ToValue, const N: usize> Params for [T; N] {
    fn into_values(self) -> Vec<Value> {
        self.iter().map(ToValue::to_value).collect()
    }
}

#[doc(hidden)]
#[macro_export]
macro_rules! __db_params {
    () => { ::std::vec::Vec::<$crate::db::Value>::new() };
    ($($x:expr),+ $(,)?) => {
        ::std::vec![$($crate::db::ToValue::to_value(&$x)),+]
    };
}
pub use crate::__db_params as params;

// ---- 读取 ----

pub trait FromValue: Sized {
    fn from_value(v: Value, idx: usize) -> Result<Self>;
}

fn mismatch<T>(idx: usize, expected: &'static str, v: &Value) -> Result<T> {
    Err(DbError::Type {
        idx,
        expected,
        got: v.kind(),
    })
}

impl FromValue for Value {
    fn from_value(v: Value, _: usize) -> Result<Self> {
        Ok(v)
    }
}

impl FromValue for i64 {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        match v {
            Value::Int(i) => Ok(i),
            other => mismatch(idx, "integer", &other),
        }
    }
}

macro_rules! int_from_value {
    ($($t:ty),*) => {$(
        impl FromValue for $t {
            fn from_value(v: Value, idx: usize) -> Result<Self> {
                let i = i64::from_value(v, idx)?;
                <$t>::try_from(i).map_err(|_| DbError::Type {
                    idx,
                    expected: stringify!($t),
                    got: "out-of-range integer",
                })
            }
        }
    )*};
}
int_from_value!(i32, u32, u64, usize);

impl FromValue for bool {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        Ok(i64::from_value(v, idx)? != 0)
    }
}

impl FromValue for f64 {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        match v {
            Value::Real(f) => Ok(f),
            Value::Int(i) => Ok(i as f64),
            other => mismatch(idx, "real", &other),
        }
    }
}

impl FromValue for String {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        match v {
            Value::Text(s) => Ok(s),
            other => mismatch(idx, "text", &other),
        }
    }
}

impl FromValue for Vec<u8> {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        match v {
            Value::Blob(b) => Ok(b),
            Value::Text(s) => Ok(s.into_bytes()),
            other => mismatch(idx, "blob", &other),
        }
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(v: Value, idx: usize) -> Result<Self> {
        match v {
            Value::Null => Ok(None),
            v => T::from_value(v, idx).map(Some),
        }
    }
}

/// 一行结果，列按 `SELECT` 中的顺序编号。
#[derive(Debug, Clone)]
pub struct Row {
    values: Vec<Value>,
}

impl Row {
    pub fn get<T: FromValue>(&self, idx: usize) -> Result<T> {
        let v = self.values.get(idx).ok_or(DbError::Column(idx))?;
        T::from_value(v.clone(), idx)
    }
}

// ---- 连接 ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

/// 打开哪一个数据库，由 `[database]` 决定，见 [`crate::config::DatabaseConfig`]。
#[derive(Debug, Clone)]
pub enum Target {
    Sqlite(PathBuf),
    Postgres(Box<PgSettings>),
}

enum Inner {
    Sqlite(sqlite::Sqlite),
    Pg(Box<pg::PgConn>),
}

/// 同步存储 API 的兼容边界。Main 使用多线程 Tokio：进入阻塞区前将调度核心
/// 交还运行时，使网络、计时器等其他任务可以继续。离线命令和单线程测试不使用该边界。
/// 这里不改变连接、事务或锁的所有权，也不把同一个 future 内的等待变成可取消操作。
pub(crate) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// 一条数据库连接。调用都是同步的；`Store` 用互斥锁保证同一时刻只有一个调用者。
pub struct Conn {
    inner: Inner,
}

impl Conn {
    pub fn backend(&self) -> Backend {
        match self.inner {
            Inner::Sqlite(_) => Backend::Sqlite,
            Inner::Pg(_) => Backend::Postgres,
        }
    }

    /// 执行一条语句，返回受影响的行数。
    pub fn execute(&self, sql: &str, params: impl Params) -> Result<usize> {
        let p = params.into_values();
        blocking(|| match &self.inner {
            Inner::Sqlite(c) => c.execute(sql, &p),
            Inner::Pg(c) => c.execute(sql, &p),
        })
    }

    /// 执行查询并取回全部行。
    pub fn query(&self, sql: &str, params: impl Params) -> Result<Vec<Row>> {
        let p = params.into_values();
        let rows = blocking(|| match &self.inner {
            Inner::Sqlite(c) => c.query(sql, &p),
            Inner::Pg(c) => c.query(sql, &p),
        })?;
        Ok(rows.into_iter().map(|values| Row { values }).collect())
    }

    /// 取第一行，没有行时返回 [`DbError::NoRows`]。
    pub fn query_row<T, F>(&self, sql: &str, params: impl Params, f: F) -> Result<T>
    where
        F: FnOnce(&Row) -> Result<T>,
    {
        let rows = self.query(sql, params)?;
        let row = rows.first().ok_or(DbError::NoRows)?;
        f(row)
    }

    pub fn prepare<'a>(&'a self, sql: &'a str) -> Result<Statement<'a>> {
        Ok(Statement { conn: self, sql })
    }

    /// 执行多条不带参数的语句。按原文执行，不做方言改写。
    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        blocking(|| match &self.inner {
            Inner::Sqlite(c) => c.batch(sql),
            Inner::Pg(c) => c.batch(sql),
        })
    }

    /// 开始事务。未提交的事务在析构时回滚。
    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        blocking(|| match &self.inner {
            Inner::Sqlite(c) => c.batch("BEGIN"),
            Inner::Pg(c) => c.begin(),
        })?;
        Ok(Transaction {
            conn: self,
            done: false,
        })
    }

    fn end(&self, commit: bool) -> Result<()> {
        blocking(|| match &self.inner {
            Inner::Sqlite(c) => c.batch(if commit { "COMMIT" } else { "ROLLBACK" }),
            Inner::Pg(c) => c.end(commit),
        })
    }
}

pub struct Statement<'a> {
    conn: &'a Conn,
    sql: &'a str,
}

impl Statement<'_> {
    pub fn query_map<T, F>(
        &self,
        params: impl Params,
        mut f: F,
    ) -> Result<std::vec::IntoIter<Result<T>>>
    where
        F: FnMut(&Row) -> Result<T>,
    {
        let rows = self.conn.query(self.sql, params)?;
        Ok(rows.iter().map(&mut f).collect::<Vec<_>>().into_iter())
    }
}

pub struct Transaction<'a> {
    conn: &'a Conn,
    done: bool,
}

impl Transaction<'_> {
    pub fn commit(mut self) -> Result<()> {
        self.done = true;
        self.conn.end(true)
    }
}

impl std::ops::Deref for Transaction<'_> {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.conn
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.end(false);
        }
    }
}

// ---- 打开与迁移 ----

pub fn open(target: &Target) -> anyhow::Result<Conn> {
    match target {
        Target::Sqlite(path) => open_sqlite(path),
        Target::Postgres(s) => {
            tracing::info!("数据库：PostgreSQL {}，schema {}", s.describe(), s.schema);
            let conn = Conn {
                inner: Inner::Pg(Box::new(pg::PgConn::open(s)?)),
            };
            migrate(&conn)?;
            Ok(conn)
        }
    }
}

pub fn open_sqlite(path: &Path) -> anyhow::Result<Conn> {
    let conn = Conn {
        inner: Inner::Sqlite(sqlite::Sqlite::open(path)?),
    };
    migrate(&conn)?;
    Ok(conn)
}

/// 只供测试：打开数据库并只迁移到 `version`，之后可再用 [`migrate_all`] 升到最新。
#[cfg(test)]
pub(crate) fn open_at(target: &Target, version: usize) -> anyhow::Result<Conn> {
    let conn = match target {
        Target::Sqlite(path) => Conn {
            inner: Inner::Sqlite(sqlite::Sqlite::open(path)?),
        },
        Target::Postgres(s) => Conn {
            inner: Inner::Pg(Box::new(pg::PgConn::open(s)?)),
        },
    };
    migrate_to(&conn, Some(version))?;
    Ok(conn)
}

#[cfg(test)]
pub(crate) fn migrate_all(conn: &Conn) -> anyhow::Result<()> {
    migrate(conn)
}

#[cfg(test)]
mod v4_tests;
#[cfg(test)]
mod v6_tests;
#[cfg(test)]
mod v9_tests;

pub fn open_in_memory() -> anyhow::Result<Conn> {
    let conn = Conn {
        inner: Inner::Sqlite(sqlite::Sqlite::open_in_memory()?),
    };
    migrate(&conn)?;
    Ok(conn)
}

/// 两种后端的迁移版本号一致。数据库比程序新时拒绝运行。
fn migrate(conn: &Conn) -> anyhow::Result<()> {
    migrate_to(conn, None)
}

/// 迁移到 `upto` 版本（`None` 为最新）。测试用它构造旧版本的数据库。
fn migrate_to(conn: &Conn, upto: Option<usize>) -> anyhow::Result<()> {
    let (scripts, version) = match &conn.inner {
        Inner::Sqlite(c) => (schema::SQLITE, c.user_version()?),
        Inner::Pg(c) => (schema::POSTGRES, c.schema_version()?),
    };
    debug_assert_eq!(schema::SQLITE.len(), schema::POSTGRES.len());
    let target = scripts.len() as i64;
    if version > target {
        anyhow::bail!("数据库格式版本 {version} 比本程序支持的 {target} 新");
    }
    let end = upto.unwrap_or(scripts.len()).min(scripts.len());
    for (i, sql) in scripts.iter().enumerate().take(end).skip(version as usize) {
        let v = (i + 1) as i64;
        match &conn.inner {
            Inner::Sqlite(c) => c.apply_migration(sql, v)?,
            Inner::Pg(c) => c.apply_migration(sql, v)?,
        }
    }
    Ok(())
}

/// 表名与列名，按名称排序。用于核对两种后端的表结构一致。
pub fn columns(conn: &Conn) -> Result<Vec<(String, String)>> {
    let sql = match conn.backend() {
        Backend::Sqlite => {
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p
             WHERE m.type='table' AND m.name NOT LIKE 'sqlite_%'"
        }
        Backend::Postgres => {
            "SELECT table_name::text, column_name::text FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name <> 'agent_os_schema'"
        }
    };
    let mut v: Vec<(String, String)> = conn
        .prepare(sql)?
        .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_>>()?;
    v.sort();
    Ok(v)
}
#[cfg(test)]
mod v11_tests;

#[cfg(test)]
mod blocking_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// 单个 Tokio worker 下慢库操作/锁等待仍不能占住调度核心。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn synchronous_db_wait_returns_scheduler_core() {
        let fx = crate::testutil::fixture();
        let s = fx.store.clone();
        let (holding, held) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let lock = Arc::new(Mutex::new(()));
        let lock2 = lock.clone();
        let guard_thread = std::thread::spawn(move || {
            let _db = s.conn();
            let _guard = lock2.lock().unwrap();
            holding.send(()).unwrap();
            // 防止旧实现令整个测试无限挂起。
            let _ = released.recv_timeout(Duration::from_secs(5));
        });
        held.await.unwrap();
        let s = fx.store.clone();
        let (started, begin) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            started.send(()).unwrap();
            let _db = s.conn();
        });
        begin.await.unwrap();
        // 调度等待锁任务，然后保证另一任务能在锁仍被持有时运行。
        let responsive = tokio::spawn(async move { lock.try_lock().is_err() })
            .await
            .unwrap();
        assert!(responsive, "数据库锁等待阻塞了唯一工作线程");
        release.send(()).unwrap();
        waiter.await.unwrap();
        guard_thread.join().unwrap();
    }

    /// PostgreSQL 测试任务中实际等待远端 SQL，其他任务不应等到该查询结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn slow_postgres_query_does_not_starve_scheduler() {
        let fx = crate::testutil::fixture();
        if fx.store.conn().backend() != super::Backend::Postgres {
            return;
        }
        let s = fx.store.clone();
        let (started, begin) = tokio::sync::oneshot::channel();
        let slow = tokio::spawn(async move {
            let conn = s.conn();
            started.send(()).unwrap();
            conn.query("SELECT 1 FROM pg_sleep(1)", ()).unwrap();
        });
        begin.await.unwrap();
        let responsive = tokio::spawn(async {}).await;
        assert!(responsive.is_ok());
        assert!(!slow.is_finished(), "SQL 等待占用了唯一工作线程");
        slow.await.unwrap();
    }
}
