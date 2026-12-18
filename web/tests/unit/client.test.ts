import { afterEach, describe, expect, it, vi } from 'vitest'
import { ApiError, buildUrl, newKey, onUnauthorized, request, setCsrfToken } from '@/api/client'

function mockFetch(status: number, body: unknown) {
  const fn = vi.fn(async () => new Response(body === undefined ? null : JSON.stringify(body), { status }))
  vi.stubGlobal('fetch', fn)
  return fn
}

afterEach(() => {
  vi.unstubAllGlobals()
  setCsrfToken(null)
})

describe('request', () => {
  it('GET 不带 CSRF 头，修改请求带 CSRF、幂等键和前提条件', async () => {
    setCsrfToken('tok')
    const fn = mockFetch(200, { ok: true })
    await request('/api/x')
    let headers = (fn.mock.calls[0] as unknown as [string, RequestInit])[1].headers as Record<string, string>
    expect(headers['X-CSRF-Token']).toBeUndefined()

    await request('/api/x', { method: 'PATCH', body: { a: 1 }, idempotencyKey: 'k1', ifMatch: 3 })
    const [url, init] = fn.mock.calls[1] as unknown as [string, RequestInit]
    headers = init.headers as Record<string, string>
    expect(url).toBe('/api/x')
    expect(headers['X-CSRF-Token']).toBe('tok')
    expect(headers['Idempotency-Key']).toBe('k1')
    expect(headers['If-Match']).toBe('3')
    expect(headers['Content-Type']).toBe('application/json')
    expect(init.body).toBe('{"a":1}')
  })

  it('错误响应转为 ApiError，保留 current', async () => {
    mockFetch(409, { error: 'config_conflict', message: '配置已被修改', current: { config_rev: 5 } })
    const e = await request('/api/x', { method: 'PATCH' }).catch((x: unknown) => x)
    expect(e).toBeInstanceOf(ApiError)
    const err = e as ApiError
    expect(err.status).toBe(409)
    expect(err.code).toBe('config_conflict')
    expect(err.message).toBe('配置已被修改')
    expect(err.current<{ config_rev: number }>()?.config_rev).toBe(5)
  })

  it('无 JSON 的错误给出通用文字', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('oops', { status: 502 })))
    const e = (await request('/api/x').catch((x: unknown) => x)) as ApiError
    expect(e.code).toBe('http_502')
    expect(e.message).toContain('502')
  })

  it('网络错误转为 status 0', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => Promise.reject(new TypeError('failed'))))
    const e = (await request('/api/x').catch((x: unknown) => x)) as ApiError
    expect(e.status).toBe(0)
    expect(e.code).toBe('network')
  })

  it('401 通知监听者', async () => {
    const seen = vi.fn()
    const off = onUnauthorized(seen)
    mockFetch(401, { error: 'unauthenticated', message: '请先登录' })
    await request('/api/x').catch(() => undefined)
    expect(seen).toHaveBeenCalledOnce()
    off()
  })

  it('204 返回 undefined', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(null, { status: 204 })))
    await expect(request('/api/x', { method: 'DELETE' })).resolves.toBeUndefined()
  })
})

describe('buildUrl 与 newKey', () => {
  it('跳过空参数', () => {
    expect(buildUrl('/a', { x: 1, y: undefined, z: null, w: false })).toBe('/a?x=1&w=false')
    expect(buildUrl('/a')).toBe('/a')
  })
  it('每次生成不同的键', () => {
    const a = newKey()
    expect(a).toMatch(/^[0-9a-f-]{32,36}$/)
    expect(newKey()).not.toBe(a)
  })
})
