// 各组接口。路径与参数见 docs/proposals/16-admin-console.md 的接口表。

import { request, newKey } from './client'
import type {
  AuditEntry,
  HardwareActivity,
  HardwareEnabled,
  InstanceHardware,
  NodeHardware,
  UsbipDevice,
  BackendEvent,
  BackendView,
  CodexAccount,
  NodeDetail,
  NodeEndpoints,
  NodeInvite,
  NodeInviteText,
  NodeSummary,
  CodexLogin,
  ConfigRevision,
  InstanceDetail,
  InstanceInput,
  InstanceList,
  Job,
  JobOutput,
  MemoryFile,
  WorkspaceUsage,
  MemoryFileName,
  MemoryListing,
  MemorySnapshot,
  MemoryVersion,
  MemoryWriteResult,
  Meta,
  Operation,
  PromptPreview,
  SendResult,
  SessionInfo,
  TimelinePage,
} from './types'

const enc = encodeURIComponent
const inst = (id: string) => `/api/instances/${enc(id)}`

export const api = {
  session: () => request<SessionInfo>('/api/session'),
  login: (username: string, password: string) =>
    request<SessionInfo>('/api/session', { method: 'POST', body: { username, password } }),
  logout: (device?: string | null) => request<void>('/api/session', { method: 'DELETE', query: { push_device: device } }),

  meta: () => request<Meta>('/api/meta'),
  instances: (archived = false) =>
    request<InstanceList>('/api/instances', { query: { archived: archived || undefined } }),
  instance: (id: string) => request<InstanceDetail>(inst(id)),
  create: (body: InstanceInput, key: string) =>
    request<InstanceDetail>('/api/instances', { method: 'POST', body, idempotencyKey: key }),
  update: (id: string, rev: number, body: InstanceInput) =>
    request<InstanceDetail>(inst(id), { method: 'PATCH', body, ifMatch: rev }),
  operate: (
    id: string,
    kind: string,
    key: string,
    extra: { force?: boolean; confirm?: boolean; confirm_name?: string } = {},
  ) =>
    request<Operation>(`${inst(id)}/operations`, {
      method: 'POST',
      body: { kind, ...extra },
      idempotencyKey: key,
    }),
  operation: (op: string) => request<Operation>(`/api/operations/${enc(op)}`),
  promptPreview: (id: string) => request<PromptPreview>(`${inst(id)}/prompt-preview`),
  revisions: (id: string) =>
    request<{ config_rev: number; items: ConfigRevision[] }>(`${inst(id)}/config-revisions`),
  restoreRevision: (id: string, rev: number, current: number) =>
    request<InstanceDetail>(`${inst(id)}/config-revisions/${rev}/restore`, {
      method: 'POST',
      ifMatch: current,
    }),
  setManager: (id: string, can_manage: boolean) =>
    request<InstanceDetail>(`${inst(id)}/manage`, { method: 'PUT', body: { can_manage } }),
  closePort: (id: string, target: number) =>
    request<unknown>(`${inst(id)}/ports/${target}`, { method: 'DELETE' }),
  unarchive: (id: string) => request<InstanceDetail>(`${inst(id)}/unarchive`, { method: 'POST' }),
  resumePeers: (a: string, b: string) =>
    request<unknown>('/api/peer-pauses/resume', {
      method: 'POST',
      body: { a, b },
      idempotencyKey: newKey(),
    }),

  timeline: (id: string, q: { before?: number; after?: number; limit?: number }) =>
    request<TimelinePage>(`${inst(id)}/timeline`, { query: q }),
  streamUrl: (id: string, after: number) => `${inst(id)}/stream?after=${after}`,
  send: (id: string, client_msg_id: string, body: string) =>
    request<SendResult>(`${inst(id)}/messages`, { method: 'POST', body: { client_msg_id, body } }),

  jobs: (id: string) => request<{ items: Job[] }>(`${inst(id)}/jobs`),
  jobOutput: (id: string, job: string, after?: number, limit = 200) =>
    request<JobOutput>(`${inst(id)}/jobs/${enc(job)}/output`, { query: { after, limit } }),
  cancelJob: (id: string, job: string) =>
    request<unknown>(`${inst(id)}/jobs/${enc(job)}/cancel`, { method: 'POST' }),

  memory: (id: string) => request<MemoryListing>(`${inst(id)}/memory`),
  workspaceUsage: (id: string) => request<WorkspaceUsage>(`${inst(id)}/workspace/usage`),
  memorySnapshot: (id: string) => request<MemorySnapshot>(`${inst(id)}/memory/snapshot`),
  memoryVersions: (id: string, file?: string) =>
    request<{ items: MemoryVersion[] }>(`${inst(id)}/memory/versions`, { query: { file } }),
  readMemory: (id: string, file: MemoryFileName) =>
    request<MemoryFile>(`${inst(id)}/memory/${memoryPath(file)}`),
  writeMemory: (id: string, file: MemoryFileName, content: string, version: string | null) =>
    request<MemoryWriteResult>(`${inst(id)}/memory/${memoryPath(file)}`, {
      method: 'PUT',
      body: { content },
      ...(version ? { ifMatch: version } : { ifNoneMatch: '*' }),
    }),
  deleteMemory: (id: string, file: MemoryFileName, version: string) =>
    request<unknown>(`${inst(id)}/memory/${memoryPath(file)}`, { method: 'DELETE', ifMatch: version }),
  tidy: (id: string) => request<unknown>(`${inst(id)}/memory/tidy`, { method: 'POST' }),

  accounts: () => request<{ items: CodexAccount[] }>('/api/codex/accounts'),
  nodes: () => request<{ items: NodeSummary[] }>('/api/nodes'),
  nodeHardware: (id: string) => request<NodeHardware>(`/api/nodes/${enc(id)}/hardware`),
  enableHardware: (node: string, key: string, name: string, params: Record<string, unknown>) =>
    request<HardwareEnabled>(`/api/nodes/${enc(node)}/hardware`, {
      method: 'POST',
      body: { key, name, params },
    }),
  updateHardware: (hw: string, body: { name?: string; params?: Record<string, unknown> }) =>
    request<HardwareEnabled>(`/api/hardware/${enc(hw)}`, { method: 'PATCH', body }),
  disableHardware: (hw: string) => request<{ ok: boolean }>(`/api/hardware/${enc(hw)}`, { method: 'DELETE' }),
  grantHardware: (hw: string, instance: string) =>
    request<HardwareEnabled>(`/api/hardware/${enc(hw)}/grants/${enc(instance)}`, { method: 'PUT', body: {} }),
  revokeHardware: (hw: string, instance: string) =>
    request<HardwareEnabled>(`/api/hardware/${enc(hw)}/grants/${enc(instance)}`, { method: 'DELETE' }),
  instanceHardware: (id: string) => request<InstanceHardware>(`/api/instances/${enc(id)}/hardware`),
  addHardware: (node: string, body: Record<string, unknown>) =>
    request<HardwareEnabled>(`/api/nodes/${enc(node)}/hardware`, { method: 'POST', body }),
  listUsbipDevices: (node: string, body: { host: string; port?: number }, signal?: AbortSignal) =>
    request<{ items: UsbipDevice[] }>(`/api/nodes/${enc(node)}/usbip/list`, { method: 'POST', body, signal }),
  addUsbipSource: (node: string, body: { host: string; port: number; busid: string }) =>
    request<{ id: string }>(`/api/nodes/${enc(node)}/usbip`, { method: 'POST', body }),
  removeUsbipSource: (id: string) => request<{ ok: boolean }>(`/api/usbip/${enc(id)}`, { method: 'DELETE' }),
  ejectHardware: (hw: string) => request<HardwareEnabled>(`/api/hardware/${enc(hw)}/eject`, { method: 'POST', body: {} }),
  hardwareActivity: (hw: string) => request<HardwareActivity>(`/api/hardware/${enc(hw)}/activity`),
  node: (id: string, machine: boolean) => request<NodeDetail>(`/api/nodes/${enc(id)}`, { query: { machine } }),
  renameNode: (id: string, name: string) =>
    request<NodeSummary>(`/api/nodes/${enc(id)}`, { method: 'PATCH', body: { name } }),
  revokeNode: (id: string) => request<NodeSummary>(`/api/nodes/${enc(id)}/revoke`, { method: 'POST' }),
  nodeInvites: () => request<{ items: NodeInvite[] }>('/api/node-invites'),
  createNodeInvite: () => request<NodeInviteText>('/api/node-invites', { method: 'POST' }),
  claimNodeInvite: (id: string) =>
    request<NodeInviteText>(`/api/node-invites/${enc(id)}/claim`, { method: 'POST' }),
  revokeNodeInvite: (id: string) =>
    request<NodeInvite>(`/api/node-invites/${enc(id)}/revoke`, { method: 'POST' }),
  nodeEndpoints: () => request<NodeEndpoints>('/api/node-endpoints'),
  setNodeEndpoints: (endpoints: string[]) =>
    request<NodeEndpoints>('/api/node-endpoints', { method: 'PUT', body: { endpoints } }),
  createAccount: (body: { id: string; name?: string; method: string; api_key_connection?: string }) =>
    request<CodexAccount>('/api/codex/accounts', { method: 'POST', body }),
  deleteAccount: (id: string) =>
    request<void>(`/api/codex/accounts/${enc(id)}`, { method: 'DELETE' }),
  loginAccount: (id: string, type: string) =>
    request<CodexLogin>(`/api/codex/accounts/${enc(id)}/login`, { method: 'POST', body: { type } }),
  logoutAccount: (id: string) =>
    request<unknown>(`/api/codex/accounts/${enc(id)}/logout`, { method: 'POST' }),
  backend: (id: string) => request<BackendView>(`${inst(id)}/backend`),
  backendEvents: (id: string, session: number, requestId: number, after: number) =>
    request<{ items: BackendEvent[] }>(`${inst(id)}/backend/sessions/${session}/events`, {
      query: { request: requestId, after },
    }),
  interrupt: (id: string) => request<unknown>(`${inst(id)}/backend/interrupt`, { method: 'POST' }),

  audit: (before?: number) =>
    request<{ items: AuditEntry[] }>('/api/audit', { query: { before, limit: 100 } }),
}

/** `entries/<name>` 的名称单独编码，其余为固定路径。 */
export function memoryPath(file: MemoryFileName): string {
  if (file === 'agents' || file === 'index') return file
  return `entries/${enc(file.slice('entries/'.length))}`
}

export { newKey }
