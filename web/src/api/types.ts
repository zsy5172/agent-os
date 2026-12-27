// 接口的响应结构，取自后端实际返回的 JSON（见 admin-backend.md）。
import type { RelayState } from '@/lib/nodes'

export type InstanceState =
  | 'stopped'
  | 'starting'
  | 'waiting'
  | 'thinking'
  | 'executing'
  | 'stopping'
  | 'resetting'
  | 'paused'
  | 'error'

export interface SessionInfo {
  live?: boolean
  configured: boolean
  authenticated: boolean
  problem?: string | null
  username?: string
  csrf_token?: string
  expires_at?: string
  idle_timeout_minutes?: number
}

export type Isolation = 'kvm' | 'container'

export interface RuntimeSettings {
  base_system: string
  cpu: number
  memory_mb: number
  pids: number
  network: string
  /** 运行方式（25）。 */
  isolation: Isolation
}

export interface IsolationChoices {
  /** 新建可选的方式，第一项为默认值。 */
  available: Isolation[]
  unavailable: { isolation: Isolation; reason: string }[]
}

export interface ModelConnection {
  name: string
  kind?: string
  models: string[]
  context_tokens?: number
  max_output_tokens?: number
}

export interface Meta {
  backends: string[]
  base_systems: string[]
  codex: { configured: boolean; problem: string | null; version: string | null }
  default_prompt: string
  default_runtime: RuntimeSettings
  driver: string
  limits: {
    agents_snapshot_bytes: number
    codex_prompt_chars: number
    description_chars: number
    index_snapshot_bytes: number
    index_snapshot_lines: number
    memory_file_bytes: number
    message_bytes: number
    prompt_bytes: number
  }
  max_instances: number
  model_connections: ModelConnection[]
}

export interface Operation {
  id: string
  instance_id: string | null
  actor: string
  kind: string
  params: Record<string, unknown>
  phase: string
  result: string | null
  error: string | null
  started_at: string
  finished_at: string | null
}

export function operationDone(op: Operation): boolean {
  return op.phase === 'succeeded' || op.phase === 'failed'
}

export interface InstanceSummary {
  id: string
  name: string
  description: string
  enabled: boolean
  archived: boolean
  state: InstanceState
  can_manage: boolean
  last_activity_at: string | null
  last_error: string | null
  operation: Operation | null
  pending_runtime: boolean
  /** 已应用的运行方式（25）。 */
  isolation: Isolation
  /** 所属执行节点（18），创建后不变。 */
  node_id: string
  /** 固定地址（20）。联网实例第一次启动前分配。 */
  address: string | null
}

export interface PeerPause {
  id: number
  a: string
  a_name: string
  b: string
  b_name: string
  paused_at: string
}

export interface InstanceList {
  counts: { enabled: number; running: number; total: number }
  items: InstanceSummary[]
  peer_pauses: PeerPause[]
}

export interface RuntimeDiff {
  field: keyof RuntimeSettings | string
  applied: unknown
  pending: unknown
}

export interface Stats {
  cpu_percent: number | null
  memory_bytes: number | null
  pids: number | null
  lan_address: string | null
  tools: string | null
  protocol: number | null
}

/** 实例申请的网页端口：`port` 是 Main 上的，`target` 是实例里的。 */
export interface InstancePort {
  port: number
  target: number
  name: string
  created_at: string
  url: string | null
  listening: boolean
}

export interface InstanceDetail extends InstanceSummary {
  /** 已应用的运行方式（25）。 */
  isolation: Isolation
  archived_at: string | null
  auto_memory: boolean
  backend: string
  codex_account: string | null
  codex_prompt: string
  config_rev: number
  console_route: string
  created_at: string
  updated_at: string
  started_at: string | null
  decision: number
  epoch: number
  jobs_running: number
  last_boot: { seq: number; at: string; boot: Record<string, unknown> } | null
  main_session: number | null
  model: string
  model_connection: string
  /** 申请到的网页端口。 */
  ports: InstancePort[]
  prompt: string
  prompt_is_default: boolean
  recent_operations: Operation[]
  routes: string[]
  runtime: RuntimeSettings
  runtime_pending: RuntimeSettings
  runtime_diff: RuntimeDiff[]
  stats: Stats | null
}

export interface InstanceInput {
  name?: string
  description?: string
  backend?: string
  model_connection?: string
  model?: string
  prompt?: string
  auto_memory?: boolean
  routes?: string[]
  runtime?: Partial<RuntimeSettings>
  codex_account?: string
  codex_prompt?: string
  start?: boolean
  /** 只用于新建。 */
  node_id?: string
}

/** 执行节点（18）。 */
export interface NodeSummary {
  id: string
  name: string
  kind: 'local' | 'remote'
  status: 'active' | 'revoked' | 'left'
  /** Main 是否有它的当前会话；本机节点恒为真（19）。 */
  online: boolean
  endpoints_digest: string | null
  endpoints_synced: boolean
  checks: NodeCheck[]
  available: boolean
  problem: string | null
  arch: string | null
  version: string | null
  /** 本次会话选定的节点协议版本；本机节点和离线时为空。 */
  protocol: number | null
  base_systems: string[]
  /** 运行方式（25）。 */
  isolation: IsolationChoices
  /** 本机节点不支持虚拟机时为真，页面一直提示（25）。 */
  kvm_hint: boolean
  relay: RelayState | null
  instances: number
  last_seen_at: string | null
  created_at: string
  revoked_at: string | null
}

export interface NodeDetail extends NodeSummary {
  machine?: {
    cpus: number | null
    load: number | null
    memory_mb: number | null
    memory_free_mb: number | null
    disk_mb: number | null
    disk_free_mb: number | null
  } | null
  latency_ms?: number | null
  allocated?: { cpu: number; memory_mb: number }
  instance_list: { id: string; name: string; archived: boolean }[]
}

export interface NodeCheck {
  name: string
  ok: boolean
  detail: string
}

/** 节点邀请（19）。列表不含令牌和邀请文本。 */
export interface NodeInvite {
  id: string
  status: 'pending_claim' | 'ready' | 'used' | 'revoked' | 'expired'
  created_by: string
  claim_deadline: string | null
  expires_at: string | null
  node_id: string | null
  created_at: string
  updated_at: string
}

/** 创建或领取邀请的答复，`invite` 只出现这一次。 */
export interface NodeInviteText {
  id: string
  status: 'ready'
  expires_at: string
  invite: string
}

export interface NodeEndpoints {
  endpoints: string[]
  digest: string
}

export interface ConfigRevision {
  rev: number
  auto_memory: boolean
  backend: string
  codex_account: string | null
  codex_prompt: string
  created_at: string
  model: string
  model_connection: string
  prompt: string
}

export interface PromptPreview {
  backend: string
  config_rev: number
  model: string
  model_connection: string
  system_prompt: string
  codex: unknown
  memory_snapshot: { text?: string; digest?: string; agents_truncated?: boolean; index_truncated?: boolean } | null
}

// ---- 会话记录 ----

interface ItemBase {
  seq: number
  at: string
  terminal: string
}

export interface MessageInItem extends ItemBase {
  type: 'message.in'
  body: string
  from: string
  source: string
  message_id: string
  event_seq?: number
  sent_at?: string
  sender_instance?: string
  reply_ref?: string
  kind?: string
  /** 即时消息来信（22）：绑定名、引用摘要和附件。 */
  route_label?: string | null
  quote?: string
  attachments?: ImAttachment[]
}

/** 即时消息来信里的一个附件（22）。有原件时可用 `digest` 读取，写入工作区后状态为 `written`。 */
export interface ImAttachment {
  idx: number
  kind: string
  name: string | null
  digest: string | null
  path: string | null
  state: string
  note: string | null
  mime: string | null
  size: number | null
}

export interface MessageOutItem extends ItemBase {
  type: 'message.out'
  body: string
  kind: 'reply' | 'progress' | 'ask' | string
  out_id: string
  reply_to: string | null
  route: string | null
  status: 'queued' | 'held' | 'delivered' | 'unknown' | 'failed' | string
  error_code?: string
  to_instance?: string
}

export interface ScriptItem extends ItemBase {
  type: 'script'
  body: string
  script_id: string
  epoch: number
  decision: number
  job_id: string | null
  phase: string
}

export interface ObservationItem extends ItemBase {
  type: 'observation'
  script_id: string
  job_id: string | null
  stdout: string
  stderr: string
  stdout_tail?: string
  stderr_tail?: string
  stdout_total?: number
  stderr_total?: number
  display_truncated?: boolean
  exit: number | null
  signal: string | null
  background: string | null
  truncated: boolean
  truncated_total: number | null
  notes?: string[]
}

export interface JobItem extends ItemBase {
  type: 'job'
  job_id: string
  event: 'started' | 'done' | 'cancelled' | string
  command?: string
  exit?: number | null
  signal?: string | null
}

export interface GenerationItem extends ItemBase {
  type: 'generation'
  status: string
  reason?: string | null
  /** 原生工具模式下的最终回答。delivered 表示已写入发件箱，送达状态看 message.out。 */
  final_answer?: string
  delivered?: boolean
  out_id?: string | null
  auto_reply_to?: string | null
  model?: string
  connection?: string
  error?: string
}

export interface SystemItem extends ItemBase {
  type: 'system'
  kind: string
  text?: string
  reason?: string
  epoch?: number
  /** 提醒模型用命令回复来信，正文是写给模型的。unsent 表示刚才的最终回答没有发出。 */
  reply_reminder?: boolean
  unsent?: boolean
}

export interface AttachmentItem extends ItemBase {
  type: 'attachment'
  digest: string
  path: string
  mime: 'image/png' | 'image/jpeg' | 'audio/wav' | 'audio/mpeg' | 'application/pdf'
  bytes: number
  /** 图片。 */
  width?: number
  height?: number
  /** 音频。 */
  seconds?: number
}

/** Codex 主后端的一个回合。最终回答已发出时，发出的那条在前面的 `message.out` 里。 */
export interface BackendTurnItem extends ItemBase {
  type: 'backend.turn'
  request_id: number
  /** 会话标签，例如 `s2`。 */
  session: string
  phase: 'completed' | 'failed' | 'interrupted' | 'unknown' | string
  final_answer: string | null
  delivered: boolean
  out_id: string | null
  /** 没有发出最终回答的原因。 */
  reason: string | null
  diagnostic: string | null
}

export type TimelineItem =
  | MessageInItem
  | MessageOutItem
  | ScriptItem
  | ObservationItem
  | JobItem
  | GenerationItem
  | SystemItem
  | AttachmentItem
  | BackendTurnItem

export interface TimelinePage {
  items: TimelineItem[]
  has_more: boolean
  latest_seq: number
}

export interface SendResult {
  message_id: string
  seq: number
  duplicate: boolean
  delivery: string
  state: string
}

// ---- 作业 ----

export interface Job {
  job_id: string
  epoch: number
  command: string
  state: string
  started_at: string
  ended_at: string | null
  exit_code: number | null
  signal: string | null
  restarts: number
  cancelled_by_admin: boolean
}

export interface JobOutput {
  job: Job
  blocks: { block: number; stream: string; data: string; terminal: string }[]
  gaps: { from: number; to: number }[]
  next_after: number | null
}

// ---- 记忆 ----

export type MemoryFileName = 'agents' | 'index' | `entries/${string}`

export interface MemoryFileInfo {
  file: MemoryFileName
  path: string
  exists: boolean
  size: number | null
  modified_at: string | null
  problem: string | null
  snapshot_truncated: boolean
}

export interface MemoryEntryInfo {
  file: MemoryFileName
  name: string
  filename: string
  description: string | null
  type: string | null
  size: number | null
  modified_at: string | null
  problem: string | null
  editable: boolean
}

export interface MemoryListing {
  agents: MemoryFileInfo
  index: MemoryFileInfo
  entries: MemoryEntryInfo[]
  auto_memory: boolean
  config_rev: number
  directory_problem: string | null
  limits: {
    agents_snapshot_bytes: number
    file_bytes: number
    index_snapshot_bytes: number
    index_snapshot_lines: number
  }
  window_snapshot: unknown
}

export interface MemoryFile {
  file: MemoryFileName
  path: string
  content: string
  sha256: string
  size: number
  modified_at: string | null
  lossy: boolean
}

export interface MemoryWriteResult extends MemoryFile {
  created?: boolean
  index_updated?: boolean
  snapshot_warning: string | null
}

export interface SnapshotText {
  text: string
  digest: string
  agents_truncated: boolean
  index_truncated: boolean
}

export interface MemorySnapshot {
  disk: SnapshotText
  window: (SnapshotText & { created_at?: string }) | null
}

export interface MemoryVersion {
  id: number
  file: string
  content: string
  sha256: string
  actor: string
  created_at: string
}

// ---- Codex ----

export interface CodexAccount {
  id: string
  name: string
  method: 'chatgpt' | 'api_key' | string
  api_key_connection: string | null
  status: string
  identity: Record<string, unknown> | null
  diagnostic: string | null
  created_at: string
  updated_at: string
  users: unknown[]
  process: 'running' | 'starting' | 'unavailable' | string
}

export interface CodexLogin {
  verification_url?: string
  user_code?: string
  [k: string]: unknown
}

export interface BackendSession {
  id: number
  role: string
  status: string
  backend_version: string
  account: string | null
  thread_id: string | null
  epoch: number
  handoff_summary: string | null
  created_at: string
  updated_at: string
}

/** 工作区用量，见 docs/implementation/admin-backend.md 的“工作区用量”。 */
export interface WorkspaceUsage {
  bytes: number
  files: number
  dirs: number
  measured_at: string
  /** 到达统计上限，数值只是已统计的部分。 */
  partial: boolean
  skipped_mounts: number
}

export interface BackendEvent {
  seq: number
  request_id: number | null
  kind: 'started' | 'progress' | 'output' | 'retry' | 'error' | string
  content: {
    type?: string
    command?: string
    exit_code?: number
    output?: string
    status?: string
    text?: string
    phase?: string | null
    message?: string
  } | null
  at: string
}

export interface BackendView {
  backend: string
  codex_account: string | null
  main_session: BackendSession | null
  previous_main_sessions: BackendSession[]
  sub_sessions: BackendSession[]
  recent_requests: {
    id: number
    session_id: number
    kind: string
    phase: string
    final_answer: string | null
    diagnostic: string | null
    created_at: string
    updated_at: string
    /** 未结算且最近一条事件是重试时才有（agent-backends.md“重试与错误通知”）。 */
    retrying?: { message: string; at: string }
  }[]
}

// ---- 审计 ----

export interface AuditEntry {
  id: number
  at: string
  actor: string
  action: string
  instance_id: string | null
  result: string
  source_addr: string | null
  session: string | null
  detail: Record<string, unknown> | null
}

// ---- 硬件（24）----

export type HardwareKind = 'usb' | 'serial' | 'i2c' | 'gpio'

export interface HardwareGrant {
  instance: string
  name: string
  granted_by: string
  granted_at: string
  revoke_pending: boolean
}

export interface HardwareEnabled {
  id: string
  node_id: string
  key: string
  kind: HardwareKind
  name: string
  params: Record<string, unknown>
  label: string
  detail: string
  enabled_at: string
  enabled_by: string
  grant: HardwareGrant | null
  /** 硬件流已接通（24 第 2 批起）。 */
  connected?: boolean
  /** U 盘已弹出，这一代不再接通（第 4 批）。 */
  ejected?: boolean
  /** 序列号重复：原来按序列号启用的行已停用。 */
  conflict?: boolean
  warning?: string
}

export interface HardwareInterface {
  number: number
  class: string
  subclass: string
  protocol: string
  driver?: string
  nodes: string[]
  net: boolean
}

export interface HardwareDevice {
  id: string
  kind: HardwareKind
  label: string
  detail: string
  vendor?: string
  product?: string
  serial_tail?: string
  by_port: boolean
  speed?: string
  interfaces: HardwareInterface[]
  state: 'free' | 'host'
  reason?: string
  supported: boolean
  enabled: HardwareEnabled | null
  /** 管理员登记的 USB/IP 来源（第 5 批）。 */
  source?: { host: string; port: number; busid: string }
}

export interface HardwareController {
  id: string
  label: string
  lines?: number
  registered?: number[]
}

export interface UsbipDevice {
  busid: string
  vendor: number
  product: number
}

export interface NodeHardware {
  node_id: string
  online: boolean
  reported: boolean
  allow: HardwareKind[] | null
  allow_remote: boolean | null
  allow_usbip: boolean | null
  devices: HardwareDevice[]
  missing: HardwareEnabled[]
  added: HardwareEnabled[]
  gpio: HardwareController[]
  i2c: HardwareController[]
}

export interface HardwareOp {
  at: number
  op: 'set' | 'direction' | 'safe'
  value: number
}

export interface HardwareActivity {
  connected: boolean
  ops: HardwareOp[]
  error?: string
}

export interface InstanceHardware {
  instance: string
  items: HardwareEnabled[]
}
