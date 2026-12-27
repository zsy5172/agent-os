// 节点页的小工具（19）：地址列表的拆分和校验与服务端一致，见 docs/implementation/nodes.md。

import type { NodeSummary } from '@/api/types'

export const MAX_ENDPOINTS = 16
export const MAX_ENDPOINT_LEN = 256

/** 文本框每行一个地址，去掉空行和首尾空白。 */
export function splitEndpoints(text: string): string[] {
  return text
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
}

function validHost(h: string): boolean {
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(h)) return h.split('.').every((p) => Number(p) <= 255)
  return (
    h.length <= 253 &&
    h.split('.').every((l) => /^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/.test(l))
  )
}

function validPort(p: string | undefined): boolean {
  if (p === undefined || !/^\d+$/.test(p)) return false
  const n = Number(p)
  return n > 0 && n < 65536
}

function checkAuthority(a: string, needPort: boolean): boolean {
  let host: string
  let port: string | undefined
  if (a.startsWith('[')) {
    const i = a.indexOf(']')
    if (i < 0) return false
    host = a.slice(1, i)
    const rest = a.slice(i + 1)
    if (rest && !rest.startsWith(':')) return false
    port = rest ? rest.slice(1) : undefined
    if (!host.includes(':')) return false
  } else {
    const i = a.lastIndexOf(':')
    if (i >= 0) {
      host = a.slice(0, i)
      port = a.slice(i + 1)
      if (host.includes(':')) return false
    } else {
      host = a
    }
    if (!host || !validHost(host)) return false
  }
  if (port === undefined) return !needPort
  return validPort(port)
}

/** 单个地址的问题；合法时为 null。只做常见检查，最终以服务端校验为准。 */
export function endpointProblem(s: string): string | null {
  if (!s || s.length > MAX_ENDPOINT_LEN) return `地址长度须为 1 到 ${MAX_ENDPOINT_LEN} 个字符`
  if (!/^[\x21-\x7e]+$/.test(s)) return `${s}：只能包含可见 ASCII 字符`
  if (s.startsWith('wss://')) {
    const rest = s.slice(6)
    const i = rest.indexOf('/')
    const auth = i < 0 ? rest : rest.slice(0, i)
    const path = i < 0 ? '/' : rest.slice(i)
    if (/[?#]/.test(path) || auth.includes('@')) return `${s}：不能带查询、片段或用户信息`
    return checkAuthority(auth, false) ? null : `${s}：主机或端口无效`
  }
  if (s.includes('://')) return `${s}：只支持 host:port 或 wss:// 地址`
  return checkAuthority(s, true) ? null : `${s}：须为 host:port，IPv6 写在 [] 里`
}

/** 整个列表的问题；合法时为 null。空列表合法（表示不接受新节点）。 */
export function endpointsProblem(list: string[]): string | null {
  if (list.length > MAX_ENDPOINTS) return `最多 ${MAX_ENDPOINTS} 个地址`
  for (let i = 0; i < list.length; i++) {
    const p = endpointProblem(list[i])
    if (p) return p
    if (list.indexOf(list[i]) !== i) return `${list[i]} 重复`
  }
  return null
}

const INVITE_STATUS: Record<string, string> = {
  pending_claim: '待领取',
  ready: '待用',
  used: '已用',
  revoked: '已撤销',
  expired: '已过期',
}

export function inviteStatusText(s: string): string {
  return INVITE_STATUS[s] ?? s
}

/** 节点的问题去掉开头的错误码，便于显示。 */
export function problemText(p: string | null): string {
  if (!p) return ''
  const i = p.indexOf('：')
  return i > 0 && /^[a-z_]+$/.test(p.slice(0, i)) ? p.slice(i + 1) : p
}

export interface RelayState {
  revision: string
  intercept: string[]
  conflicts: { subnet: string; reason: string }[]
  problem: string | null
}

/** 跨节点转发的状态，一行一项（20）。没有远端网段时为空。 */
export function relayLines(r: RelayState | null | undefined): string[] {
  if (!r) return []
  const out: string[] = []
  if (r.problem) out.push(`跨节点转发不可用：${r.problem}`)
  else if (r.intercept.length) out.push(`跨节点转发：${r.intercept.join('、')}`)
  for (const c of r.conflicts) out.push(`网段 ${c.subnet} 冲突，不转发：${c.reason}`)
  return out
}

/** 远端节点的程序版本与 Main 不同时的说明。能否一起工作由节点协议决定。 */
export function versionNote(
  node: Pick<NodeSummary, 'kind' | 'version' | 'protocol'>,
  all: Pick<NodeSummary, 'kind' | 'version'>[],
): string {
  const main = all.find((n) => n.kind === 'local')?.version
  if (node.kind === 'local' || !main || !node.version || node.version === main) return ''
  return `与 Main 版本 ${main} 不同` + (node.protocol ? `，使用节点协议 ${node.protocol}` : '')
}
