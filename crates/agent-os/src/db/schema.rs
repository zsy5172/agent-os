//! 表结构迁移。两种后端的版本号一一对应：第 N 项迁移到版本 N。
//! SQLite 写法见 04、管理端后端与 Runtime 实现记录；PostgreSQL 的类型对照见
//! `docs/implementation/storage.md` 的“表结构对照”。新增迁移时两边同时增加。

pub const SQLITE: &[&str] = &[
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
    // 3：取消本机模型代理（13 号提案改为宿主侧 Codex 后端）。
    r#"
ALTER TABLE instances DROP COLUMN model_proxy;
ALTER TABLE instance_configs DROP COLUMN model_proxy;
"#,
    // 4：管理 Agent 与实例间消息（docs/implementation/main-agent.md 的“数据表”）。
    r#"
ALTER TABLE instances ADD COLUMN can_manage INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN description TEXT NOT NULL DEFAULT '';
ALTER TABLE instances ADD COLUMN archived_routes TEXT NOT NULL DEFAULT '[]';
CREATE UNIQUE INDEX instances_one_manager ON instances(can_manage) WHERE can_manage = 1;
CREATE UNIQUE INDEX events_agent_key ON events(external_id) WHERE source = 'agent';
CREATE TABLE outbox_v4 (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  kind TEXT NOT NULL,
  reply_to INTEGER REFERENCES events(seq),
  route TEXT NOT NULL,
  body TEXT NOT NULL,
  status TEXT NOT NULL,
  at TEXT NOT NULL,
  timeline_seq INTEGER,
  target_instance TEXT REFERENCES instances(id),
  target_seq INTEGER,
  idem_key TEXT,
  digest TEXT,
  UNIQUE(instance_id, idem_key)
);
INSERT INTO outbox_v4 (id, instance_id, kind, reply_to, route, body, status, at, timeline_seq)
  SELECT id, instance_id, kind, reply_to, route, body, status, at, timeline_seq FROM outbox;
DROP TABLE outbox;
ALTER TABLE outbox_v4 RENAME TO outbox;
CREATE INDEX outbox_target ON outbox(target_instance, target_seq);
CREATE INDEX outbox_pair ON outbox(instance_id, target_instance, at);
CREATE TABLE operations_v4 (
  id TEXT PRIMARY KEY,
  instance_id TEXT REFERENCES instances(id),
  actor TEXT NOT NULL,
  kind TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  digest TEXT,
  params TEXT NOT NULL,
  phase TEXT NOT NULL,
  result TEXT,
  error TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  UNIQUE(actor, idempotency_key)
);
INSERT INTO operations_v4 (id, instance_id, actor, kind, idempotency_key, params, phase, result,
    error, started_at, finished_at)
  SELECT id, instance_id, 'legacy:' || instance_id, kind, idempotency_key, params, phase, result,
    error, started_at, finished_at FROM operations;
DROP TABLE operations;
ALTER TABLE operations_v4 RENAME TO operations;
CREATE INDEX operations_instance ON operations(instance_id, started_at);
CREATE TABLE peer_pauses (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_a TEXT NOT NULL REFERENCES instances(id),
  instance_b TEXT NOT NULL REFERENCES instances(id),
  paused_at TEXT NOT NULL,
  resumed_at TEXT,
  resumed_by TEXT
);
CREATE INDEX peer_pauses_pair ON peer_pauses(instance_a, instance_b);
CREATE TABLE memory_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  file TEXT NOT NULL,
  content TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  actor TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX memory_versions_instance ON memory_versions(instance_id, file, id);
ALTER TABLE admin_audit ADD COLUMN actor TEXT;
"#,
];

pub const POSTGRES: &[&str] = &[
    r#"
CREATE TABLE instances (
  id TEXT COLLATE "C" PRIMARY KEY,
  epoch BIGINT NOT NULL DEFAULT 0,
  decision BIGINT NOT NULL DEFAULT 0,
  state TEXT COLLATE "C" NOT NULL,
  runsc_id TEXT COLLATE "C" UNIQUE,
  workspace_id TEXT COLLATE "C" NOT NULL UNIQUE,
  prompt TEXT COLLATE "C" NOT NULL,
  config_rev BIGINT NOT NULL,
  name TEXT COLLATE "C" NOT NULL,
  enabled BIGINT NOT NULL DEFAULT 0,
  archived BIGINT NOT NULL DEFAULT 0,
  backend TEXT COLLATE "C" NOT NULL,
  model_connection TEXT COLLATE "C" NOT NULL,
  model TEXT COLLATE "C" NOT NULL,
  model_proxy BIGINT NOT NULL,
  auto_memory BIGINT NOT NULL,
  runtime_applied TEXT COLLATE "C" NOT NULL,
  runtime_pending TEXT COLLATE "C" NOT NULL,
  last_error TEXT COLLATE "C",
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL,
  started_at TEXT COLLATE "C",
  last_activity_at TEXT COLLATE "C",
  archived_at TEXT COLLATE "C"
);
CREATE TABLE instance_configs (
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  rev BIGINT NOT NULL,
  prompt TEXT COLLATE "C" NOT NULL,
  backend TEXT COLLATE "C" NOT NULL,
  model_connection TEXT COLLATE "C" NOT NULL,
  model TEXT COLLATE "C" NOT NULL,
  model_proxy BIGINT NOT NULL,
  auto_memory BIGINT NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY(instance_id, rev)
);
CREATE TABLE instance_routes (
  route TEXT COLLATE "C" PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id)
);
CREATE TABLE events (
  seq BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  source TEXT COLLATE "C" NOT NULL,
  external_id TEXT COLLATE "C" NOT NULL,
  body TEXT COLLATE "C" NOT NULL,
  sender TEXT COLLATE "C",
  at TEXT COLLATE "C" NOT NULL,
  wake BIGINT NOT NULL DEFAULT 1,
  UNIQUE(instance_id, source, external_id)
);
CREATE TABLE scripts (
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  id TEXT COLLATE "C" NOT NULL,
  epoch BIGINT NOT NULL,
  decision BIGINT NOT NULL,
  body BYTEA NOT NULL,
  phase TEXT COLLATE "C" NOT NULL,
  job_id TEXT COLLATE "C",
  at TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY(instance_id, id),
  UNIQUE(instance_id, job_id)
);
CREATE TABLE outbox (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  kind TEXT COLLATE "C" NOT NULL,
  reply_to BIGINT NOT NULL REFERENCES events(seq),
  route TEXT COLLATE "C" NOT NULL,
  body TEXT COLLATE "C" NOT NULL,
  status TEXT COLLATE "C" NOT NULL,
  at TEXT COLLATE "C" NOT NULL,
  timeline_seq BIGINT
);
CREATE TABLE jobs (
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  job_id TEXT COLLATE "C" NOT NULL,
  epoch BIGINT NOT NULL,
  command TEXT COLLATE "C" NOT NULL,
  state TEXT COLLATE "C" NOT NULL,
  started_at TEXT COLLATE "C" NOT NULL,
  ended_at TEXT COLLATE "C",
  exit_code BIGINT,
  signal TEXT COLLATE "C",
  restarts BIGINT NOT NULL DEFAULT 0,
  cancelled_by_admin BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY(instance_id, job_id)
);
CREATE TABLE job_output (
  instance_id TEXT COLLATE "C" NOT NULL,
  job_id TEXT COLLATE "C" NOT NULL,
  block BIGINT NOT NULL,
  stream TEXT COLLATE "C" NOT NULL,
  data BYTEA NOT NULL,
  PRIMARY KEY(instance_id, job_id, block),
  FOREIGN KEY(instance_id, job_id) REFERENCES jobs(instance_id, job_id)
);
CREATE TABLE job_output_gaps (
  instance_id TEXT COLLATE "C" NOT NULL,
  job_id TEXT COLLATE "C" NOT NULL,
  from_block BIGINT NOT NULL,
  to_block BIGINT NOT NULL,
  FOREIGN KEY(instance_id, job_id) REFERENCES jobs(instance_id, job_id)
);
CREATE TABLE timeline (
  seq BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  type TEXT COLLATE "C" NOT NULL,
  at TEXT COLLATE "C" NOT NULL,
  payload TEXT COLLATE "C" NOT NULL
);
CREATE INDEX timeline_instance ON timeline(instance_id, seq);
CREATE TABLE memory_snapshots (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  digest TEXT COLLATE "C" NOT NULL,
  content TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL
);
CREATE TABLE operations (
  id TEXT COLLATE "C" PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  kind TEXT COLLATE "C" NOT NULL,
  idempotency_key TEXT COLLATE "C" NOT NULL,
  params TEXT COLLATE "C" NOT NULL,
  phase TEXT COLLATE "C" NOT NULL,
  result TEXT COLLATE "C",
  error TEXT COLLATE "C",
  started_at TEXT COLLATE "C" NOT NULL,
  finished_at TEXT COLLATE "C",
  UNIQUE(instance_id, idempotency_key)
);
CREATE TABLE admin_sessions (
  token_hash TEXT COLLATE "C" PRIMARY KEY,
  csrf TEXT COLLATE "C" NOT NULL,
  password_fp TEXT COLLATE "C" NOT NULL,
  username TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL,
  last_seen_at TEXT COLLATE "C" NOT NULL,
  source_addr TEXT COLLATE "C" NOT NULL,
  secure BIGINT NOT NULL
);
CREATE TABLE admin_login_failures (
  key TEXT COLLATE "C" PRIMARY KEY,
  failures BIGINT NOT NULL,
  window_start TEXT COLLATE "C" NOT NULL,
  next_allowed TEXT COLLATE "C"
);
CREATE TABLE admin_audit (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  at TEXT COLLATE "C" NOT NULL,
  session TEXT COLLATE "C",
  source_addr TEXT COLLATE "C" NOT NULL,
  action TEXT COLLATE "C" NOT NULL,
  instance_id TEXT COLLATE "C",
  result TEXT COLLATE "C" NOT NULL,
  detail TEXT COLLATE "C" NOT NULL
);
"#,
    // 2：Runtime（docs/implementation/runtime.md 的“数据表”）。
    r#"
ALTER TABLE timeline ADD COLUMN wake BIGINT NOT NULL DEFAULT 0;
UPDATE timeline SET wake=1 WHERE type='message.in'
  OR (type='system' AND (payload::jsonb->>'kind') IN ('booted','schedule'))
  OR (type='job' AND (payload::jsonb->>'event')='done');
CREATE INDEX timeline_wake ON timeline(instance_id, wake, seq);
ALTER TABLE instances ADD COLUMN delivered_seq BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN window_start BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN window_snapshot BIGINT;
ALTER TABLE instances ADD COLUMN window_summary TEXT COLLATE "C";
ALTER TABLE instances ADD COLUMN next_job BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN boot_id TEXT COLLATE "C";
ALTER TABLE instances ADD COLUMN compact_warn BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN rounds BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN crashes TEXT COLLATE "C" NOT NULL DEFAULT '[]';
ALTER TABLE jobs ADD COLUMN kind TEXT COLLATE "C" NOT NULL DEFAULT 'command';
ALTER TABLE jobs ADD COLUMN foreground BIGINT NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN final_block BIGINT;
ALTER TABLE jobs ADD COLUMN cursor BIGINT;
ALTER TABLE scripts ADD COLUMN wait BIGINT NOT NULL DEFAULT 0;
CREATE TABLE schedules (
  id TEXT COLLATE "C" PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  kind TEXT COLLATE "C" NOT NULL,
  spec TEXT COLLATE "C" NOT NULL,
  tz TEXT COLLATE "C",
  message TEXT COLLATE "C" NOT NULL,
  next_at TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL
);
CREATE INDEX schedules_due ON schedules(next_at);
"#,
    // 3：取消本机模型代理（13 号提案改为宿主侧 Codex 后端）。
    r#"
ALTER TABLE instances DROP COLUMN model_proxy;
ALTER TABLE instance_configs DROP COLUMN model_proxy;
"#,
    // 4：管理 Agent 与实例间消息（docs/implementation/main-agent.md 的“数据表”）。
    r#"
ALTER TABLE instances ADD COLUMN can_manage BIGINT NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN description TEXT COLLATE "C" NOT NULL DEFAULT '';
ALTER TABLE instances ADD COLUMN archived_routes TEXT COLLATE "C" NOT NULL DEFAULT '[]';
CREATE UNIQUE INDEX instances_one_manager ON instances(can_manage) WHERE can_manage = 1;
CREATE UNIQUE INDEX events_agent_key ON events(external_id) WHERE source = 'agent';
ALTER TABLE outbox ALTER COLUMN reply_to DROP NOT NULL;
ALTER TABLE outbox ADD COLUMN target_instance TEXT COLLATE "C" REFERENCES instances(id);
ALTER TABLE outbox ADD COLUMN target_seq BIGINT;
ALTER TABLE outbox ADD COLUMN idem_key TEXT COLLATE "C";
ALTER TABLE outbox ADD COLUMN digest TEXT COLLATE "C";
ALTER TABLE outbox ADD CONSTRAINT outbox_instance_id_idem_key_key UNIQUE (instance_id, idem_key);
CREATE INDEX outbox_target ON outbox(target_instance, target_seq);
CREATE INDEX outbox_pair ON outbox(instance_id, target_instance, at);
ALTER TABLE operations ALTER COLUMN instance_id DROP NOT NULL;
ALTER TABLE operations ADD COLUMN actor TEXT COLLATE "C";
UPDATE operations SET actor = 'legacy:' || instance_id;
ALTER TABLE operations ALTER COLUMN actor SET NOT NULL;
ALTER TABLE operations ADD COLUMN digest TEXT COLLATE "C";
ALTER TABLE operations DROP CONSTRAINT operations_instance_id_idempotency_key_key;
ALTER TABLE operations ADD CONSTRAINT operations_actor_idempotency_key_key UNIQUE (actor, idempotency_key);
CREATE INDEX operations_instance ON operations(instance_id, started_at);
CREATE TABLE peer_pauses (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_a TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  instance_b TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  paused_at TEXT COLLATE "C" NOT NULL,
  resumed_at TEXT COLLATE "C",
  resumed_by TEXT COLLATE "C"
);
CREATE INDEX peer_pauses_pair ON peer_pauses(instance_a, instance_b);
CREATE TABLE memory_versions (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  file TEXT COLLATE "C" NOT NULL,
  content TEXT COLLATE "C" NOT NULL,
  sha256 TEXT COLLATE "C" NOT NULL,
  actor TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL
);
CREATE INDEX memory_versions_instance ON memory_versions(instance_id, file, id);
ALTER TABLE admin_audit ADD COLUMN actor TEXT COLLATE "C";
"#,
];
