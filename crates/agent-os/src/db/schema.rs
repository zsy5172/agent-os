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
    // 5：Codex 后端（docs/implementation/agent-backends.md 的“数据表”）。
    r#"
CREATE TABLE codex_accounts (
  id TEXT PRIMARY KEY,
  uid INTEGER NOT NULL UNIQUE,
  name TEXT NOT NULL,
  method TEXT NOT NULL,
  api_key_connection TEXT,
  status TEXT NOT NULL,
  identity TEXT,
  diagnostic TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
ALTER TABLE instances ADD COLUMN codex_account TEXT REFERENCES codex_accounts(id);
ALTER TABLE instances ADD COLUMN codex_prompt TEXT NOT NULL DEFAULT '';
ALTER TABLE instances ADD COLUMN main_session INTEGER;
ALTER TABLE instance_configs ADD COLUMN codex_account TEXT;
ALTER TABLE instance_configs ADD COLUMN codex_prompt TEXT NOT NULL DEFAULT '';
CREATE TABLE backend_sessions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  role TEXT NOT NULL,
  parent_session INTEGER,
  backend TEXT NOT NULL,
  backend_version TEXT NOT NULL,
  account TEXT,
  account_identity TEXT,
  thread_id TEXT,
  cwd TEXT NOT NULL,
  status TEXT NOT NULL,
  epoch INTEGER NOT NULL,
  instructions_sha TEXT,
  handoff_summary TEXT,
  next_event INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX backend_sessions_instance ON backend_sessions(instance_id, role, status);
CREATE TABLE backend_requests (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL REFERENCES backend_sessions(id),
  instance_id TEXT NOT NULL REFERENCES instances(id),
  epoch INTEGER NOT NULL,
  decision INTEGER NOT NULL,
  kind TEXT NOT NULL,
  batch TEXT NOT NULL DEFAULT '[]',
  upto INTEGER,
  input TEXT,
  auto_reply_to INTEGER,
  route TEXT,
  client_id TEXT NOT NULL UNIQUE,
  turn_id TEXT,
  phase TEXT NOT NULL,
  final_answer TEXT,
  diagnostic TEXT,
  notified INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX backend_requests_session ON backend_requests(session_id, phase);
CREATE TABLE backend_events (
  session_id INTEGER NOT NULL REFERENCES backend_sessions(id),
  seq INTEGER NOT NULL,
  request_id INTEGER,
  kind TEXT NOT NULL,
  turn_id TEXT,
  item_id TEXT,
  content TEXT NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
);
ALTER TABLE outbox ADD COLUMN request_id INTEGER;
CREATE UNIQUE INDEX outbox_auto_reply ON outbox(instance_id, reply_to, request_id, kind)
  WHERE request_id IS NOT NULL;
"#,
    // 6：执行节点与实例归属（docs/implementation/nodes.md 的“数据表”）。
    r#"
CREATE TABLE nodes (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  status TEXT NOT NULL,
  public_key TEXT UNIQUE,
  arch TEXT,
  version TEXT,
  report TEXT NOT NULL DEFAULT '{}',
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  revoked_at TEXT
);
INSERT INTO nodes (id, name, kind, status, created_at, updated_at)
  VALUES ('local', '本机', 'local', 'active',
    strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));
ALTER TABLE instances ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local' REFERENCES nodes(id);
"#,
    // 7：本地请求的派发连接标记与“发过中断”（agent-backends.md 的“结算”）。
    r#"
ALTER TABLE backend_requests ADD COLUMN conn_tag TEXT;
ALTER TABLE backend_requests ADD COLUMN interrupt_sent INTEGER NOT NULL DEFAULT 0;
"#,
    // 8：节点邀请和 Main 设置（nodes.md 第 2 批）。
    r#"
CREATE TABLE node_invites (
  id TEXT PRIMARY KEY,
  status TEXT NOT NULL,
  token_hash TEXT,
  created_by TEXT NOT NULL,
  claim_deadline TEXT,
  expires_at TEXT,
  public_key TEXT,
  node_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE main_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
"#,
    // 9：节点子网和实例固定地址（nodes.md 第 4 批）。已有实例的安装沿用旧的默认网段。
    r#"
ALTER TABLE nodes ADD COLUMN subnet TEXT;
ALTER TABLE nodes ADD COLUMN subnet_rejected TEXT NOT NULL DEFAULT '[]';
ALTER TABLE instances ADD COLUMN address TEXT;
CREATE UNIQUE INDEX nodes_subnet ON nodes(subnet) WHERE subnet IS NOT NULL;
CREATE UNIQUE INDEX instances_address ON instances(address) WHERE address IS NOT NULL;
CREATE TABLE used_addresses (address TEXT PRIMARY KEY, released_at TEXT NOT NULL);
UPDATE nodes SET subnet = '10.88.0.0/16'
  WHERE id = 'local' AND EXISTS (SELECT 1 FROM instances);
"#,
    // 10：即时消息入口（docs/implementation/im-entry.md 的“数据表”）。
    r#"
CREATE TABLE im_entries (
  name TEXT PRIMARY KEY,
  adapter TEXT NOT NULL,
  public_id TEXT NOT NULL,
  secret TEXT,
  max_attachment_bytes BIGINT NOT NULL,
  enabled INTEGER NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT NOT NULL
);
CREATE TABLE im_chats (
  entry TEXT NOT NULL,
  chat_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  label TEXT,
  first_seen TEXT NOT NULL,
  state TEXT NOT NULL,
  PRIMARY KEY(entry, chat_key)
);
CREATE TABLE im_operators (
  route TEXT NOT NULL,
  user_id TEXT NOT NULL,
  added_at TEXT NOT NULL,
  added_by TEXT NOT NULL,
  PRIMARY KEY(route, user_id)
);
CREATE TABLE im_names (
  entry TEXT NOT NULL,
  user_id TEXT NOT NULL,
  name TEXT NOT NULL,
  PRIMARY KEY(entry, user_id)
);
CREATE TABLE im_rejections (
  route TEXT NOT NULL,
  user_id TEXT NOT NULL,
  last_at TEXT NOT NULL,
  count BIGINT NOT NULL,
  PRIMARY KEY(route, user_id)
);
CREATE TABLE im_pending (
  event_seq BIGINT PRIMARY KEY,
  entry TEXT NOT NULL,
  payload TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE TABLE im_deliveries (
  outbox_id BIGINT PRIMARY KEY,
  platform_msg_id TEXT,
  reply_token TEXT,
  mode TEXT,
  updates BIGINT NOT NULL DEFAULT 0,
  update_exhausted INTEGER NOT NULL DEFAULT 0,
  waiting_contact INTEGER NOT NULL DEFAULT 0,
  error_code TEXT
);
CREATE TABLE attachments (
  digest TEXT PRIMARY KEY,
  mime TEXT NOT NULL,
  size BIGINT NOT NULL,
  created_at TEXT NOT NULL,
  purged_at TEXT
);
CREATE TABLE event_attachments (
  event_seq BIGINT NOT NULL,
  idx BIGINT NOT NULL,
  platform_kind TEXT NOT NULL,
  file_name TEXT,
  digest TEXT,
  workspace_path TEXT,
  state TEXT NOT NULL,
  note TEXT,
  PRIMARY KEY(event_seq, idx)
);
"#,
    // 11：即时消息入口的跨绑定入站凭据与未结算发送。
    r#"
CREATE TABLE im_inbound_receipts (
  entry TEXT NOT NULL,
  adapter TEXT NOT NULL,
  public_id TEXT NOT NULL,
  platform_msg_id TEXT NOT NULL,
  event_seq BIGINT NOT NULL UNIQUE REFERENCES events(seq) ON DELETE CASCADE,
  PRIMARY KEY(entry, adapter, public_id, platform_msg_id)
);
INSERT INTO im_inbound_receipts (entry, adapter, public_id, platform_msg_id, event_seq)
  SELECT i.name, i.adapter, i.public_id, e.external_id, MIN(e.seq)
  FROM events e JOIN im_entries i ON i.name = e.source
  GROUP BY i.name, i.adapter, i.public_id, e.external_id;
ALTER TABLE im_deliveries ADD COLUMN attempt_mode TEXT;
"#,
    // 12：管理页 Web Push 设备和持久队列。
    r#"
CREATE TABLE admin_push_devices (
 id TEXT PRIMARY KEY, username TEXT NOT NULL, password_fp TEXT NOT NULL,
 device_name TEXT NOT NULL, endpoint_host TEXT NOT NULL, secret TEXT NOT NULL,
 subject TEXT NOT NULL, created_at TEXT NOT NULL, events TEXT NOT NULL,
 last_accepted_at TEXT, last_error TEXT, last_test_at TEXT
);
CREATE TABLE admin_push_queue (
 device_id TEXT NOT NULL REFERENCES admin_push_devices(id) ON DELETE CASCADE,
 event_key TEXT NOT NULL, kind TEXT NOT NULL, instance_id TEXT, at TEXT NOT NULL,
 due_at TEXT NOT NULL, expires_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
 state TEXT NOT NULL DEFAULT 'queued', count BIGINT NOT NULL DEFAULT 1, last_attempt_at TEXT,
 PRIMARY KEY (device_id, event_key)
);
CREATE INDEX admin_push_ready ON admin_push_queue (state, due_at);
"#,
    // 13：沙箱 ID 改为与运行方式无关的 runtime_id（25）。
    r#"
ALTER TABLE instances RENAME COLUMN runsc_id TO runtime_id;
"#,
    // 14：硬件、授权和 USB/IP 来源（24）。
    r#"
CREATE TABLE hardware (
  id TEXT PRIMARY KEY,
  node_id TEXT NOT NULL,
  hw_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  name TEXT NOT NULL UNIQUE,
  params TEXT NOT NULL,
  label TEXT NOT NULL,
  detail TEXT NOT NULL,
  enabled_at TEXT NOT NULL,
  enabled_by TEXT NOT NULL,
  UNIQUE (node_id, hw_key)
);
CREATE TABLE hardware_grants (
  hardware_id TEXT PRIMARY KEY REFERENCES hardware(id) ON DELETE CASCADE,
  instance_id TEXT NOT NULL,
  granted_by TEXT NOT NULL,
  granted_at TEXT NOT NULL,
  revoke_pending INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX hardware_grants_instance ON hardware_grants (instance_id);
CREATE TABLE usbip_sources (
  id TEXT PRIMARY KEY,
  node_id TEXT NOT NULL,
  host TEXT NOT NULL,
  port INTEGER NOT NULL,
  busid TEXT NOT NULL,
  vendor TEXT NOT NULL,
  product TEXT NOT NULL,
  added_at TEXT NOT NULL
);
"#,
    // 15：会话页逐条查出站状态用。
    r#"
CREATE INDEX outbox_timeline ON outbox (timeline_seq);
"#,
    // 16：实例申请的网页端口（pages.md）。
    r#"
CREATE TABLE instance_ports (
  port BIGINT PRIMARY KEY,
  instance_id TEXT NOT NULL REFERENCES instances(id),
  target BIGINT NOT NULL,
  name TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (instance_id, target)
);
"#,
    // 17：模型回答的原样输出（runtime.md“换型号与原样重放”）。
    r#"
ALTER TABLE scripts ADD COLUMN native TEXT;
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
    // 5：Codex 后端（docs/implementation/agent-backends.md 的“数据表”）。
    r#"
CREATE TABLE codex_accounts (
  id TEXT COLLATE "C" PRIMARY KEY,
  uid BIGINT NOT NULL UNIQUE,
  name TEXT COLLATE "C" NOT NULL,
  method TEXT COLLATE "C" NOT NULL,
  api_key_connection TEXT COLLATE "C",
  status TEXT COLLATE "C" NOT NULL,
  identity TEXT COLLATE "C",
  diagnostic TEXT COLLATE "C",
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL
);
ALTER TABLE instances ADD COLUMN codex_account TEXT COLLATE "C" REFERENCES codex_accounts(id);
ALTER TABLE instances ADD COLUMN codex_prompt TEXT COLLATE "C" NOT NULL DEFAULT '';
ALTER TABLE instances ADD COLUMN main_session BIGINT;
ALTER TABLE instance_configs ADD COLUMN codex_account TEXT COLLATE "C";
ALTER TABLE instance_configs ADD COLUMN codex_prompt TEXT COLLATE "C" NOT NULL DEFAULT '';
CREATE TABLE backend_sessions (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  role TEXT COLLATE "C" NOT NULL,
  parent_session BIGINT,
  backend TEXT COLLATE "C" NOT NULL,
  backend_version TEXT COLLATE "C" NOT NULL,
  account TEXT COLLATE "C",
  account_identity TEXT COLLATE "C",
  thread_id TEXT COLLATE "C",
  cwd TEXT COLLATE "C" NOT NULL,
  status TEXT COLLATE "C" NOT NULL,
  epoch BIGINT NOT NULL,
  instructions_sha TEXT COLLATE "C",
  handoff_summary TEXT COLLATE "C",
  next_event BIGINT NOT NULL DEFAULT 0,
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL
);
CREATE INDEX backend_sessions_instance ON backend_sessions(instance_id, role, status);
CREATE TABLE backend_requests (
  id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  session_id BIGINT NOT NULL REFERENCES backend_sessions(id),
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  epoch BIGINT NOT NULL,
  decision BIGINT NOT NULL,
  kind TEXT COLLATE "C" NOT NULL,
  batch TEXT COLLATE "C" NOT NULL DEFAULT '[]',
  upto BIGINT,
  input TEXT COLLATE "C",
  auto_reply_to BIGINT,
  route TEXT COLLATE "C",
  client_id TEXT COLLATE "C" NOT NULL UNIQUE,
  turn_id TEXT COLLATE "C",
  phase TEXT COLLATE "C" NOT NULL,
  final_answer TEXT COLLATE "C",
  diagnostic TEXT COLLATE "C",
  notified BIGINT NOT NULL DEFAULT 0,
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL
);
CREATE INDEX backend_requests_session ON backend_requests(session_id, phase);
CREATE TABLE backend_events (
  session_id BIGINT NOT NULL REFERENCES backend_sessions(id),
  seq BIGINT NOT NULL,
  request_id BIGINT,
  kind TEXT COLLATE "C" NOT NULL,
  turn_id TEXT COLLATE "C",
  item_id TEXT COLLATE "C",
  content TEXT COLLATE "C" NOT NULL,
  at TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY (session_id, seq)
);
ALTER TABLE outbox ADD COLUMN request_id BIGINT;
CREATE UNIQUE INDEX outbox_auto_reply ON outbox(instance_id, reply_to, request_id, kind)
  WHERE request_id IS NOT NULL;
"#,
    // 6：执行节点与实例归属。
    r#"
CREATE TABLE nodes (
  id TEXT COLLATE "C" PRIMARY KEY,
  name TEXT COLLATE "C" NOT NULL,
  kind TEXT COLLATE "C" NOT NULL,
  status TEXT COLLATE "C" NOT NULL,
  public_key TEXT COLLATE "C" UNIQUE,
  arch TEXT COLLATE "C",
  version TEXT COLLATE "C",
  report TEXT COLLATE "C" NOT NULL DEFAULT '{}',
  last_seen_at TEXT COLLATE "C",
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL,
  revoked_at TEXT COLLATE "C"
);
INSERT INTO nodes (id, name, kind, status, created_at, updated_at)
  VALUES ('local', '本机', 'local', 'active',
    to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'));
ALTER TABLE instances ADD COLUMN node_id TEXT COLLATE "C" NOT NULL DEFAULT 'local'
  REFERENCES nodes(id);
"#,
    // 7：本地请求的派发连接标记与“发过中断”（agent-backends.md 的“结算”）。
    r#"
ALTER TABLE backend_requests ADD COLUMN conn_tag TEXT COLLATE "C";
ALTER TABLE backend_requests ADD COLUMN interrupt_sent BIGINT NOT NULL DEFAULT 0;
"#,
    // 8：节点邀请和 Main 设置（nodes.md 第 2 批）。
    r#"
CREATE TABLE node_invites (
  id TEXT COLLATE "C" PRIMARY KEY,
  status TEXT COLLATE "C" NOT NULL,
  token_hash TEXT COLLATE "C",
  created_by TEXT COLLATE "C" NOT NULL,
  claim_deadline TEXT COLLATE "C",
  expires_at TEXT COLLATE "C",
  public_key TEXT COLLATE "C",
  node_id TEXT COLLATE "C",
  created_at TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL
);
CREATE TABLE main_settings (
  key TEXT COLLATE "C" PRIMARY KEY,
  value TEXT COLLATE "C" NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL
);
"#,
    // 9：节点子网和实例固定地址（nodes.md 第 4 批）。已有实例的安装沿用旧的默认网段。
    r#"
ALTER TABLE nodes ADD COLUMN subnet TEXT COLLATE "C";
ALTER TABLE nodes ADD COLUMN subnet_rejected TEXT NOT NULL DEFAULT '[]';
ALTER TABLE instances ADD COLUMN address TEXT COLLATE "C";
CREATE UNIQUE INDEX nodes_subnet ON nodes(subnet) WHERE subnet IS NOT NULL;
CREATE UNIQUE INDEX instances_address ON instances(address) WHERE address IS NOT NULL;
CREATE TABLE used_addresses (address TEXT COLLATE "C" PRIMARY KEY, released_at TEXT NOT NULL);
UPDATE nodes SET subnet = '10.88.0.0/16'
  WHERE id = 'local' AND EXISTS (SELECT 1 FROM instances);
"#,
    // 10：即时消息入口（docs/implementation/im-entry.md 的“数据表”）。
    r#"
CREATE TABLE im_entries (
  name TEXT COLLATE "C" PRIMARY KEY,
  adapter TEXT COLLATE "C" NOT NULL,
  public_id TEXT COLLATE "C" NOT NULL,
  secret TEXT COLLATE "C",
  max_attachment_bytes BIGINT NOT NULL,
  enabled BIGINT NOT NULL,
  updated_at TEXT COLLATE "C" NOT NULL,
  updated_by TEXT COLLATE "C" NOT NULL
);
CREATE TABLE im_chats (
  entry TEXT COLLATE "C" NOT NULL,
  chat_key TEXT COLLATE "C" NOT NULL,
  kind TEXT COLLATE "C" NOT NULL,
  label TEXT COLLATE "C",
  first_seen TEXT COLLATE "C" NOT NULL,
  state TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY(entry, chat_key)
);
CREATE TABLE im_operators (
  route TEXT COLLATE "C" NOT NULL,
  user_id TEXT COLLATE "C" NOT NULL,
  added_at TEXT COLLATE "C" NOT NULL,
  added_by TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY(route, user_id)
);
CREATE TABLE im_names (
  entry TEXT COLLATE "C" NOT NULL,
  user_id TEXT COLLATE "C" NOT NULL,
  name TEXT COLLATE "C" NOT NULL,
  PRIMARY KEY(entry, user_id)
);
CREATE TABLE im_rejections (
  route TEXT COLLATE "C" NOT NULL,
  user_id TEXT COLLATE "C" NOT NULL,
  last_at TEXT COLLATE "C" NOT NULL,
  count BIGINT NOT NULL,
  PRIMARY KEY(route, user_id)
);
CREATE TABLE im_pending (
  event_seq BIGINT PRIMARY KEY,
  entry TEXT COLLATE "C" NOT NULL,
  payload TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL
);
CREATE TABLE im_deliveries (
  outbox_id BIGINT PRIMARY KEY,
  platform_msg_id TEXT COLLATE "C",
  reply_token TEXT COLLATE "C",
  mode TEXT COLLATE "C",
  updates BIGINT NOT NULL DEFAULT 0,
  update_exhausted BIGINT NOT NULL DEFAULT 0,
  waiting_contact BIGINT NOT NULL DEFAULT 0,
  error_code TEXT COLLATE "C"
);
CREATE TABLE attachments (
  digest TEXT COLLATE "C" PRIMARY KEY,
  mime TEXT COLLATE "C" NOT NULL,
  size BIGINT NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL,
  purged_at TEXT COLLATE "C"
);
CREATE TABLE event_attachments (
  event_seq BIGINT NOT NULL,
  idx BIGINT NOT NULL,
  platform_kind TEXT COLLATE "C" NOT NULL,
  file_name TEXT COLLATE "C",
  digest TEXT COLLATE "C",
  workspace_path TEXT COLLATE "C",
  state TEXT COLLATE "C" NOT NULL,
  note TEXT COLLATE "C",
  PRIMARY KEY(event_seq, idx)
);
"#,
    // 11：即时消息入口的跨绑定入站凭据与未结算发送。
    r#"
CREATE TABLE im_inbound_receipts (
  entry TEXT COLLATE "C" NOT NULL,
  adapter TEXT COLLATE "C" NOT NULL,
  public_id TEXT COLLATE "C" NOT NULL,
  platform_msg_id TEXT COLLATE "C" NOT NULL,
  event_seq BIGINT NOT NULL UNIQUE REFERENCES events(seq) ON DELETE CASCADE,
  PRIMARY KEY(entry, adapter, public_id, platform_msg_id)
);
INSERT INTO im_inbound_receipts (entry, adapter, public_id, platform_msg_id, event_seq)
  SELECT i.name, i.adapter, i.public_id, e.external_id, MIN(e.seq)
  FROM events e JOIN im_entries i ON i.name = e.source
  GROUP BY i.name, i.adapter, i.public_id, e.external_id;
ALTER TABLE im_deliveries ADD COLUMN attempt_mode TEXT COLLATE "C";
"#,
    // 12：管理页 Web Push 设备和持久队列。
    r#"
CREATE TABLE admin_push_devices (
 id TEXT PRIMARY KEY, username TEXT NOT NULL, password_fp TEXT NOT NULL,
 device_name TEXT NOT NULL, endpoint_host TEXT NOT NULL, secret TEXT NOT NULL,
 subject TEXT NOT NULL, created_at TEXT NOT NULL, events TEXT NOT NULL,
 last_accepted_at TEXT, last_error TEXT, last_test_at TEXT
);
CREATE TABLE admin_push_queue (
 device_id TEXT NOT NULL REFERENCES admin_push_devices(id) ON DELETE CASCADE,
 event_key TEXT NOT NULL, kind TEXT NOT NULL, instance_id TEXT, at TEXT NOT NULL,
 due_at TEXT NOT NULL, expires_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
 state TEXT NOT NULL DEFAULT 'queued', count BIGINT NOT NULL DEFAULT 1, last_attempt_at TEXT,
 PRIMARY KEY (device_id, event_key)
);
CREATE INDEX admin_push_ready ON admin_push_queue (state, due_at);
"#,
    // 13：沙箱 ID 改为与运行方式无关的 runtime_id（25）。
    r#"
ALTER TABLE instances RENAME COLUMN runsc_id TO runtime_id;
"#,
    // 14：硬件、授权和 USB/IP 来源（24）。
    r#"
CREATE TABLE hardware (
  id TEXT COLLATE "C" PRIMARY KEY,
  node_id TEXT COLLATE "C" NOT NULL,
  hw_key TEXT COLLATE "C" NOT NULL,
  kind TEXT COLLATE "C" NOT NULL,
  name TEXT COLLATE "C" NOT NULL UNIQUE,
  params TEXT COLLATE "C" NOT NULL,
  label TEXT COLLATE "C" NOT NULL,
  detail TEXT COLLATE "C" NOT NULL,
  enabled_at TEXT COLLATE "C" NOT NULL,
  enabled_by TEXT COLLATE "C" NOT NULL,
  UNIQUE (node_id, hw_key)
);
CREATE TABLE hardware_grants (
  hardware_id TEXT COLLATE "C" PRIMARY KEY REFERENCES hardware(id) ON DELETE CASCADE,
  instance_id TEXT COLLATE "C" NOT NULL,
  granted_by TEXT COLLATE "C" NOT NULL,
  granted_at TEXT COLLATE "C" NOT NULL,
  revoke_pending INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX hardware_grants_instance ON hardware_grants (instance_id);
CREATE TABLE usbip_sources (
  id TEXT COLLATE "C" PRIMARY KEY,
  node_id TEXT COLLATE "C" NOT NULL,
  host TEXT COLLATE "C" NOT NULL,
  port INTEGER NOT NULL,
  busid TEXT COLLATE "C" NOT NULL,
  vendor TEXT COLLATE "C" NOT NULL,
  product TEXT COLLATE "C" NOT NULL,
  added_at TEXT COLLATE "C" NOT NULL
);
"#,
    // 15：会话页逐条查出站状态用。
    r#"
CREATE INDEX outbox_timeline ON outbox (timeline_seq);
"#,
    // 16：实例申请的网页端口（pages.md）。
    r#"
CREATE TABLE instance_ports (
  port BIGINT PRIMARY KEY,
  instance_id TEXT COLLATE "C" NOT NULL REFERENCES instances(id),
  target BIGINT NOT NULL,
  name TEXT COLLATE "C" NOT NULL,
  created_at TEXT COLLATE "C" NOT NULL,
  UNIQUE (instance_id, target)
);
"#,
    // 17：模型回答的原样输出（runtime.md“换型号与原样重放”）。
    r#"
ALTER TABLE scripts ADD COLUMN native TEXT COLLATE "C";
"#,
];
