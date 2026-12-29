//! SQLite 后端：WAL、外键、`synchronous=FULL`、5 秒忙等待。

use std::path::Path;

use anyhow::Context;
use rusqlite::types::{Assign, ValueRef};
use rusqlite::{Connection, ToSql};

use super::{Result, Value};

pub struct Sqlite {
    conn: Connection,
}

impl ToSql for Value {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        match self {
            Value::Null => a.assign_null(),
            Value::Int(i) => a.assign_int(*i),
            Value::Real(f) => a.assign_real(*f),
            Value::Text(s) => a.assign_transient_text(s),
            Value::Blob(b) => a.assign_transient_blob(b),
        }
    }
}

fn from_ref(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(f) => Value::Real(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

impl Sqlite {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn =
            Connection::open(path).with_context(|| format!("无法打开数据库 {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // 提交返回即已落盘：`NORMAL` 只在 checkpoint 时落盘，宿主掉电会丢掉最近几十秒里
        // 已经答复“收到”的消息。
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.set_prepared_statement_cache_capacity(256);
        Ok(Self { conn })
    }

    pub fn execute(&self, sql: &str, p: &[Value]) -> Result<usize> {
        let mut st = self.conn.prepare_cached(sql)?;
        Ok(st.execute(rusqlite::params_from_iter(p.iter()))?)
    }

    pub fn query(&self, sql: &str, p: &[Value]) -> Result<Vec<Vec<Value>>> {
        let mut st = self.conn.prepare_cached(sql)?;
        let n = st.column_count();
        let mut rows = st.query(rusqlite::params_from_iter(p.iter()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let mut v = Vec::with_capacity(n);
            for i in 0..n {
                v.push(from_ref(r.get_ref(i)?));
            }
            out.push(v);
        }
        Ok(out)
    }

    pub fn batch(&self, sql: &str) -> Result<()> {
        Ok(self.conn.execute_batch(sql)?)
    }

    pub fn user_version(&self) -> anyhow::Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// 迁移期间关闭外键检查（SQLite 不允许在开启时加带非空默认值的外键列），提交前
    /// 用 `foreign_key_check` 核对全部外键，之后重新开启。
    pub fn apply_migration(&self, sql: &str, version: i64) -> anyhow::Result<()> {
        self.conn.pragma_update(None, "foreign_keys", "OFF")?;
        self.conn.execute_batch("BEGIN")?;
        let res = self
            .conn
            .execute_batch(sql)
            .and_then(|_| self.conn.pragma_update(None, "user_version", version))
            .and_then(|_| {
                let mut st = self.conn.prepare("PRAGMA foreign_key_check")?;
                let bad = st.query([])?.next()?.is_some();
                if bad {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                        Some("迁移后外键不一致".into()),
                    ));
                }
                Ok(())
            })
            .and_then(|_| self.conn.execute_batch("COMMIT"));
        if let Err(e) = res {
            let _ = self.conn.execute_batch("ROLLBACK");
            let _ = self.conn.pragma_update(None, "foreign_keys", "ON");
            return Err(e).with_context(|| format!("数据库迁移到版本 {version} 失败"));
        }
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// 提交返回即已落盘（`FULL` 为 2）。
    #[test]
    fn commits_are_durable() {
        let dir = tempfile::tempdir().unwrap();
        let c = super::Sqlite::open(&dir.path().join("t.db")).unwrap();
        let get = |p: &str| -> String {
            c.conn
                .pragma_query_value(None, p, |r| r.get::<_, rusqlite::types::Value>(0))
                .map(|v| format!("{v:?}"))
                .unwrap()
        };
        assert_eq!(get("synchronous"), "Integer(2)");
        assert_eq!(get("journal_mode"), "Text(\"wal\")");
    }
}
