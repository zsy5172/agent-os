import { describe, expect, it } from 'vitest'
import { endpointProblem, endpointsProblem, problemText, relayLines, splitEndpoints, versionNote } from '@/lib/nodes'

describe('节点地址', () => {
  it('合法的地址', () => {
    for (const s of ['192.168.1.10:7700', 'main.example:443', '[::1]:7700', 'wss://main.example/node/v1/connect', 'wss://a.b:8443/x']) {
      expect(endpointProblem(s), s).toBeNull()
    }
  })

  it('不合法的地址', () => {
    for (const s of ['', 'host', 'host:0', 'host:x', '::1:7700', 'https://a.b/c', 'wss://a.b/c?x=1', 'wss://u@a.b/', 'bad_host:1', 'a b:1']) {
      expect(endpointProblem(s), s).not.toBeNull()
    }
  })

  it('列表：拆行、重复和数量', () => {
    expect(splitEndpoints(' a:1 \n\n b:2\n')).toEqual(['a:1', 'b:2'])
    expect(endpointsProblem(['a:1', 'a:1'])).toContain('重复')
    expect(endpointsProblem(Array.from({ length: 17 }, (_, i) => `h${i}:1`))).toContain('16')
    expect(endpointsProblem([])).toBeNull()
  })

  it('问题文字去掉错误码', () => {
    expect(problemText('node_offline：节点未连接')).toBe('节点未连接')
    expect(problemText('其他')).toBe('其他')
    expect(problemText(null)).toBe('')
  })
})

describe('跨节点转发', () => {
  it('截获、冲突和问题', () => {
    expect(relayLines(null)).toEqual([])
    expect(relayLines({ revision: 'r', intercept: [], conflicts: [], problem: null })).toEqual([])
    expect(
      relayLines({
        revision: 'r',
        intercept: ['10.90.2.0/24'],
        conflicts: [{ subnet: '10.90.3.0/24', reason: '路由 10.90.3.0/24 经 tun0' }],
        problem: null,
      }),
    ).toEqual(['跨节点转发：10.90.2.0/24', '网段 10.90.3.0/24 冲突，不转发：路由 10.90.3.0/24 经 tun0'])
    expect(relayLines({ revision: 'r', intercept: ['10.90.2.0/24'], conflicts: [], problem: '端口被占用' })).toEqual([
      '跨节点转发不可用：端口被占用',
    ])
  })
})

describe('程序版本', () => {
  it('只在与 Main 不同时说明', () => {
    const main = { kind: 'local' as const, version: '0.4.0' }
    const node = (version: string | null, protocol: number | null) => ({ kind: 'remote' as const, version, protocol })
    expect(versionNote(node('0.4.0', 2), [main])).toBe('')
    expect(versionNote(node(null, null), [main])).toBe('')
    expect(versionNote({ ...main, protocol: null }, [main])).toBe('')
    expect(versionNote(node('0.3.0', 1), [main])).toBe('与 Main 版本 0.4.0 不同，使用节点协议 1')
    expect(versionNote(node('0.3.0', null), [main])).toBe('与 Main 版本 0.4.0 不同')
  })
})
