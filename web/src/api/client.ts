// 请求封装：CSRF、幂等键、前置条件与统一的错误（见 admin-frontend.md）。

export class ApiError extends Error {
  readonly status: number
  readonly code: string
  readonly body: Record<string, unknown>

  constructor(status: number, code: string, message: string, body: Record<string, unknown> = {}) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.body = body
  }

  /** 冲突时服务端附带的当前内容。 */
  current<T>(): T | undefined {
    return this.body.current as T | undefined
  }
}

type Listener = () => void

let csrfToken = ''
const unauthorizedListeners = new Set<Listener>()

export function setCsrfToken(token: string | null | undefined): void {
  csrfToken = token ?? ''
}

export function getCsrfToken(): string {
  return csrfToken
}

/** 任何接口返回 401 时调用，用于清除登录状态并跳到登录页。 */
export function onUnauthorized(fn: Listener): () => void {
  unauthorizedListeners.add(fn)
  return () => unauthorizedListeners.delete(fn)
}

export function newKey(): string {
  const c: Crypto = globalThis.crypto
  if (typeof c.randomUUID === 'function') return c.randomUUID()
  // 非安全上下文没有 randomUUID，退回到 getRandomValues。
  const b = new Uint8Array(16)
  c.getRandomValues(b)
  return Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('')
}

export interface RequestOptions {
  method?: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'
  body?: unknown
  query?: Record<string, string | number | boolean | null | undefined>
  idempotencyKey?: string
  ifMatch?: string | number
  ifNoneMatch?: string
  signal?: AbortSignal
}

export function buildUrl(path: string, query?: RequestOptions['query']): string {
  const params = new URLSearchParams()
  for (const [k, v] of Object.entries(query ?? {})) {
    if (v !== undefined && v !== null) params.set(k, String(v))
  }
  const qs = params.toString()
  return qs ? `${path}?${qs}` : path
}

export async function request<T>(path: string, opts: RequestOptions = {}): Promise<T> {
  const method = opts.method ?? 'GET'
  const headers: Record<string, string> = { Accept: 'application/json' }
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  if (method !== 'GET' && csrfToken) headers['X-CSRF-Token'] = csrfToken
  if (opts.idempotencyKey) headers['Idempotency-Key'] = opts.idempotencyKey
  if (opts.ifMatch !== undefined) headers['If-Match'] = String(opts.ifMatch)
  if (opts.ifNoneMatch !== undefined) headers['If-None-Match'] = opts.ifNoneMatch

  let resp: Response
  try {
    resp = await fetch(buildUrl(path, opts.query), {
      method,
      headers,
      credentials: 'same-origin',
      body: opts.body === undefined ? undefined : JSON.stringify(opts.body),
      signal: opts.signal,
    })
  } catch (e) {
    if (e instanceof DOMException && e.name === 'AbortError') throw e
    throw new ApiError(0, 'network', '无法连接服务，请检查网络后重试')
  }

  if (resp.status === 204) return undefined as T
  const text = await resp.text()
  let data: unknown = undefined
  if (text) {
    try {
      data = JSON.parse(text)
    } catch {
      data = undefined
    }
  }
  if (!resp.ok) {
    const body = (data && typeof data === 'object' ? data : {}) as Record<string, unknown>
    const code = typeof body.error === 'string' ? body.error : `http_${resp.status}`
    const message =
      typeof body.message === 'string' ? body.message : `请求失败（HTTP ${resp.status}）`
    if (resp.status === 401) unauthorizedListeners.forEach((fn) => fn())
    throw new ApiError(resp.status, code, message, body)
  }
  return data as T
}

export function errorText(e: unknown): string {
  if (e instanceof ApiError) return e.message
  if (e instanceof Error) return e.message
  return String(e)
}
