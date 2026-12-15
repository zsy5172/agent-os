//! 宿主 SQLite：WAL、外键、短事务。表结构以 04 为基础，管理端新增的表见
//! `docs/implementation/admin-backend.md`。

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;

const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE instances (
  id TEXT PRIMARY KEY,
  epoch INTEGER NOT NULL DEFAULT 0,
  decision INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  runsc_id TEXT UNIQUE,
  workspace_id TEXT NOT NULL UNIQUE,
  prompt TEXT NOT NULL,
  config_rev INTEGER NOT NULL,
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0,
  archived INTEGER NOT NULL DEFAULT 0,
  backend TEXT NOT NULL,
  model_connection TEXT NOT NULL,
  model TEXT NOT NULL,
  model_proxy INTEGER NOT NULL,
  auto_memory INTEGER NOT NULL,
  runtime_applied TEXT NOT NULL,
  runtime_pending TEXT NOT NULL,
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  started_at TEXT,
  last_activity_at TEXT,
  archived_at TEXT
);
CREATE TABLE instance_configs (
  instance_id TEXT NOT NULL REFERENCES instances(id),
  rev INTEGER NOT NULL,
  prompt TEXT NOT NULL,
  backend TEXT NOT NULL,
  model_connection TEXT NOT NULL,
  model TEXT NOT NULL,
  model_proxy INTEGER NOT NULL,
  auto_memory INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY(instance_id, rev)
);
CREATE TABLE instance_routes (
  route TEXT PRIMARY KEY,
  instance_id TEXT NOT NULL REFERENCES instances(id)
);
CREATE TABLE events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  source TEXT NOT NULL,
  external_id TEXT NOT NULL,
  body TEXT NOT NULL,
  sender TEXT,
  at TEXT NOT NULL,
  wake INTEGER NOT NULL DEFAULT 1,
  UNIQUE(instance_id, source, external_id)
);
CREATE TABLE scripts (
  instance_id TEXT NOT NULL REFERENCES instances(id),
  id TEXT NOT NULL,
  epoch INTEGER NOT NULL,
  decision INTEGER NOT NULL,
  body BLOB NOT NULL,
  phase TEXT NOT NULL,
  job_id TEXT,
  at TEXT NOT NULL,
  PRIMARY KEY(instance_id, id),
  UNIQUE(instance_id, job_id)
);
CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  kind TEXT NOT NULL,
  reply_to INTEGER NOT NULL REFERENCES events(seq),
  route TEXT NOT NULL,
  body TEXT NOT NULL,
  status TEXT NOT NULL,
  at TEXT NOT NULL,
  timeline_seq INTEGER
);
CREATE TABLE jobs (
  instance_id TEXT NOT NULL REFERENCES instances(id),
  job_id TEXT NOT NULL,
  epoch INTEGER NOT NULL,
  command TEXT NOT NULL,
  state TEXT NOT NULL,
  started_at TEXT NOT NULL,
  ended_at TEXT,
  exit_code INTEGER,
  signal TEXT,
  restarts INTEGER NOT NULL DEFAULT 0,
  cancelled_by_admin INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(instance_id, job_id)
);
CREATE TABLE job_output (
  instance_id TEXT NOT NULL,
  job_id TEXT NOT NULL,
  block INTEGER NOT NULL,
  stream TEXT NOT NULL,
  data BLOB NOT NULL,
  PRIMARY KEY(instance_id, job_id, block),
  FOREIGN KEY(instance_id, job_id) REFERENCES jobs(instance_id, job_id)
);
CREATE TABLE job_output_gaps (
  instance_id TEXT NOT NULL,
  job_id TEXT NOT NULL,
  from_block INTEGER NOT NULL,
  to_block INTEGER NOT NULL,
  FOREIGN KEY(instance_id, job_id) REFERENCES jobs(instance_id, job_id)
);
CREATE TABLE timeline (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  type TEXT NOT NULL,
  at TEXT NOT NULL,
  payload TEXT NOT NULL
);
CREATE INDEX timeline_instance ON timeline(instance_id, seq);
CREATE TABLE memory_snapshots (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  digest TEXT NOT NULL,
  content TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE TABLE operations (
  id TEXT PRIMARY KEY,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  kind TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  params TEXT NOT NULL,
  phase TEXT NOT NULL,
  result TEXT,
  error TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  UNIQUE(instance_id, idempotency_key)
);
CREATE TABLE admin_sessions (
  token_hash TEXT PRIMARY KEY,
  csrf TEXT NOT NULL,
  password_fp TEXT NOT NULL,
  username TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  source_addr TEXT NOT NULL,
  secure INTEGER NOT NULL
);
CREATE TABLE admin_login_failures (
  key TEXT PRIMARY KEY,
  failures INTEGER NOT NULL,
  window_start TEXT NOT NULL,
  next_allowed TEXT
);
CREATE TABLE admin_audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  session TEXT,
  source_addr TEXT NOT NULL,
  action TEXT NOT NULL,
  instance_id TEXT,
  result TEXT NOT NULL,
  detail TEXT NOT NULL
);
"#,
    // 2：Runtime（docs/implementation/runtime.md 的“数据表”）。
    r#"
ALTER TABLE timeline ADD COLUMN wake INTEGER NOT NULL DEFAULT 0;
UPDATE timeline SET wake=1 WHERE type='message.in'
  OR (type='system' AND json_extract(payload,'$.kind') IN ('booted','schedule'))
  OR (type='job' AND json_extract(payload,'$.event')='done');
CREATE INDEX timeline_wake ON timeline(instance_id, wake, seq);
ALTER TABLE instances ADD COLUMN delivered_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN window_start INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN window_snapshot INTEGER;
ALTER TABLE instances ADD COLUMN window_summary TEXT;
ALTER TABLE instances ADD COLUMN next_job INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN boot_id TEXT;
ALTER TABLE instances ADD COLUMN compact_warn INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN rounds INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN crashes TEXT NOT NULL DEFAULT '[]';
ALTER TABLE jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'command';
ALTER TABLE jobs ADD COLUMN foreground INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN final_block INTEGER;
ALTER TABLE jobs ADD COLUMN cursor INTEGER;
ALTER TABLE scripts ADD COLUMN wait INTEGER NOT NULL DEFAULT 0;
CREATE TABLE schedules (
  id TEXT PRIMARY KEY,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  kind TEXT NOT NULL,
  spec TEXT NOT NULL,
  tz TEXT,
  message TEXT NOT NULL,
  next_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX schedules_due ON schedules(next_at);
"#,
];

pub fn open(path: &Path) -> Result<Connection> {
    let conn =
        Connection::open(path).with_context(|| format!("无法打开数据库 {}", path.display()))?;
    init(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    init(Connection::open_in_memory()?)
}

fn init(mut conn: Connection) -> Result<Connection> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    migrate(&mut conn)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let target = MIGRATIONS.len() as i64;
    if version > target {
        anyhow::bail!("数据库格式版本 {version} 比本程序支持的 {target} 新");
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}
