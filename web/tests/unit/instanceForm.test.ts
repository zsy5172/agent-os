import { describe, expect, it } from 'vitest'
import { mergeConflict, parseRoutes, patchInput, type InstanceFormState } from '@/lib/instanceForm'

const base: InstanceFormState = {
  name: '日报', description: '', routes: 'mail', backend: 'native', model_connection: 'example', model: 'm1',
  codex_account: '', prompt: 'p', codex_prompt: '', auto_memory: true,
  runtime: { base_system: 'debian-13', cpu: 2, memory_mb: 4096, pids: 4096, network: 'lan', isolation: 'kvm' },
  node_id: 'local',
}
const clone = (f: InstanceFormState): InstanceFormState => ({ ...f, runtime: { ...f.runtime } })

describe('instanceForm', () => {
  it('拆分消息入口', () => {
    expect(parseRoutes(' a, b，c\nd ')).toEqual(['a', 'b', 'c', 'd'])
  })
  it('修改请求不带所属节点', () => {
    const f = { ...clone(base), node_id: 'n1' }
    expect(patchInput(base, f)).toEqual({})
  })
  it('PATCH 只带改过的字段', () => {
    const f = clone(base)
    f.name = '周报'
    f.runtime.cpu = 4
    expect(patchInput(base, f)).toEqual({ name: '周报', runtime: { cpu: 4 } })
    expect(patchInput(base, clone(base))).toEqual({})
  })
  it('入口顺序不同不算修改', () => {
    const a = { ...clone(base), routes: 'a b' }
    const b = { ...clone(base), routes: 'b, a' }
    expect(patchInput(a, b)).toEqual({})
  })
  it('冲突合并：只有对方改的采用对方的值，双方都改的列出', () => {
    const theirs = clone(base)
    theirs.description = '对方'
    theirs.model = 'm2'
    const mine = clone(base)
    mine.model = 'm3'
    mine.name = '我'
    const { merged, conflicts } = mergeConflict(base, theirs, mine)
    expect(merged.description).toBe('对方')
    expect(merged.name).toBe('我')
    expect(merged.model).toBe('m3')
    expect(conflicts).toEqual([{ field: 'model', base: 'm1', theirs: 'm2', mine: 'm3' }])
  })
})
