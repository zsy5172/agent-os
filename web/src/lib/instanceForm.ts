// 新建与设置共用的表单状态，以及与接口结构之间的转换。

import type { InstanceDetail, InstanceInput, Meta, RuntimeSettings } from '@/api/types'

export interface InstanceFormState {
  name: string
  description: string
  /** 以空白或逗号分隔的消息入口。 */
  routes: string
  backend: string
  model_connection: string
  model: string
  codex_account: string
  prompt: string
  codex_prompt: string
  auto_memory: boolean
  runtime: RuntimeSettings
  /** 所属节点（18）。只在新建时可选，不参与修改和冲突比较。 */
  node_id: string
}

export const ROUTE_NAME = /^[a-z0-9][a-z0-9._:-]{0,63}$/

export function parseRoutes(text: string): string[] {
  return text
    .split(/[\s,，]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

export function emptyForm(meta: Meta): InstanceFormState {
  const conn = meta.model_connections[0]
  return {
    name: '',
    description: '',
    routes: '',
    backend: 'native',
    model_connection: conn?.name ?? '',
    model: conn?.models[0] ?? '',
    codex_account: '',
    prompt: meta.default_prompt,
    codex_prompt: '',
    auto_memory: true,
    runtime: { ...meta.default_runtime, isolation: meta.default_runtime.isolation ?? 'gvisor' },
    node_id: 'local',
  }
}

export function formFromDetail(d: InstanceDetail): InstanceFormState {
  return {
    name: d.name,
    description: d.description,
    routes: d.routes.join(' '),
    backend: d.backend,
    model_connection: d.model_connection,
    model: d.model,
    codex_account: d.codex_account ?? '',
    prompt: d.prompt,
    codex_prompt: d.codex_prompt,
    auto_memory: d.auto_memory,
    runtime: { ...d.runtime_pending, isolation: d.runtime_pending.isolation ?? 'gvisor' },
    node_id: d.node_id,
  }
}

/** 新建请求体：只带 Codex 后端需要的 Codex 字段。 */
export function createInput(f: InstanceFormState, start: boolean): InstanceInput {
  const body: InstanceInput = {
    name: f.name.trim(),
    description: f.description.trim(),
    backend: f.backend,
    model_connection: f.model_connection,
    model: f.model.trim(),
    prompt: f.prompt,
    auto_memory: f.auto_memory,
    routes: parseRoutes(f.routes),
    runtime: { ...f.runtime },
    start,
    node_id: f.node_id,
  }
  if (f.backend === 'codex') {
    body.codex_account = f.codex_account
    body.codex_prompt = f.codex_prompt
  }
  return body
}

/** 扁平字段，用于比较和冲突合并。 */
export const FIELDS = [
  'name',
  'description',
  'routes',
  'backend',
  'model_connection',
  'model',
  'codex_account',
  'prompt',
  'codex_prompt',
  'auto_memory',
  'runtime.base_system',
  'runtime.cpu',
  'runtime.memory_mb',
  'runtime.pids',
  'runtime.network',
  'runtime.isolation',
] as const
export type Field = (typeof FIELDS)[number]

export const FIELD_LABELS: Record<Field, string> = {
  name: '显示名',
  description: '简介',
  routes: '消息入口',
  backend: '主后端',
  model_connection: '模型连接',
  model: '模型名',
  codex_account: 'Codex 账号',
  prompt: '系统提示词',
  codex_prompt: 'Codex 补充要求',
  auto_memory: '自动记忆',
  'runtime.base_system': '基础系统',
  'runtime.cpu': 'CPU',
  'runtime.memory_mb': '内存（MB）',
  'runtime.pids': '进程上限',
  'runtime.network': '网络',
  'runtime.isolation': '运行方式',
}

export function getField(f: InstanceFormState, k: Field): string | number | boolean {
  if (k.startsWith('runtime.')) return f.runtime[k.slice(8) as keyof RuntimeSettings] ?? 'gvisor'
  if (k === 'routes') return parseRoutes(f.routes).slice().sort().join(' ')
  if (k === 'name' || k === 'description' || k === 'model') return f[k].trim()
  return f[k as Exclude<Field, `runtime.${string}`>] as string | boolean
}

export function setField(f: InstanceFormState, k: Field, v: string | number | boolean): void {
  if (k.startsWith('runtime.')) {
    ;(f.runtime as unknown as Record<string, unknown>)[k.slice(8)] = v
  } else {
    ;(f as unknown as Record<string, unknown>)[k] = v
  }
}

export function changedFields(a: InstanceFormState, b: InstanceFormState): Field[] {
  return FIELDS.filter((k) => getField(a, k) !== getField(b, k))
}

/** 设置页的 PATCH 请求体：只带相对 base 改过的字段。 */
export function patchInput(base: InstanceFormState, f: InstanceFormState): InstanceInput {
  const body: InstanceInput = {}
  const runtime: Partial<RuntimeSettings> = {}
  for (const k of changedFields(base, f)) {
    if (k.startsWith('runtime.')) {
      ;(runtime as Record<string, unknown>)[k.slice(8)] = getField(f, k)
    } else if (k === 'routes') {
      body.routes = parseRoutes(f.routes)
    } else {
      ;(body as Record<string, unknown>)[k] = getField(f, k)
    }
  }
  if (Object.keys(runtime).length) body.runtime = runtime
  return body
}

export interface Conflict {
  field: Field
  base: string | number | boolean
  theirs: string | number | boolean
  mine: string | number | boolean
}

/**
 * 保存冲突时的三方比较。只有对方改过、本地没改的字段直接采用对方的值；
 * 双方都改且不同的字段交给管理员选择。
 */
export function mergeConflict(
  base: InstanceFormState,
  theirs: InstanceFormState,
  mine: InstanceFormState,
): { merged: InstanceFormState; conflicts: Conflict[] } {
  const merged: InstanceFormState = { ...mine, runtime: { ...mine.runtime } }
  const conflicts: Conflict[] = []
  for (const k of FIELDS) {
    const b = getField(base, k)
    const t = getField(theirs, k)
    const m = getField(mine, k)
    if (t === b) continue
    if (m === b) {
      setField(merged, k, k === 'routes' ? theirs.routes : t)
    } else if (m !== t) {
      conflicts.push({ field: k, base: b, theirs: t, mine: m })
    }
  }
  return { merged, conflicts }
}

export function shortValue(v: string | number | boolean): string {
  if (typeof v === 'boolean') return v ? '开' : '关'
  const s = String(v)
  if (s === '') return '（空）'
  return s.length > 80 ? `${s.slice(0, 80)}…` : s
}
