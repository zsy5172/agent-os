// 实例申请的网页端口（docs/implementation/pages.md）。网页与管理页同主机、不同端口。

type Place = Pick<Location, 'protocol' | 'hostname'>

/** 端口在当前主机上的网址。`path` 只拼接、不解析，避免 `//x` 之类改变主机。 */
export function pageUrl(port: number, path = '/', at: Place = location): string {
  return `${at.protocol}//${at.hostname}:${port}${path}`
}

/** `/open?port=N&path=…` 指向的网址，参数不对时返回 null。 */
export function openTarget(query: Record<string, unknown>, at: Place = location): string | null {
  const raw = query.port
  if (typeof raw !== 'string' || !/^[1-9]\d{0,4}$/.test(raw) || Number(raw) > 65535) return null
  const path = typeof query.path === 'string' && query.path.startsWith('/') ? query.path : '/'
  return pageUrl(Number(raw), path, at)
}

const KEY = 'aos-open'
const REPEAT_MS = 5000

/** 几秒内又回到同一个网址，说明那边还是要求登录；返回 false，停止跳转。 */
export function mayOpen(url: string, now = Date.now(), store: Storage = sessionStorage): boolean {
  try {
    const last = JSON.parse(store.getItem(KEY) ?? 'null') as { url: string; at: number } | null
    store.setItem(KEY, JSON.stringify({ url, at: now }))
    return !last || last.url !== url || now - last.at > REPEAT_MS
  } catch {
    return true
  }
}
