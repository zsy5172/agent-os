import { describe, expect, it } from 'vitest'
import type { IsolationChoices } from '@/api/types'
import { availableLine, isolationLabel, selectable, unavailableLines } from '@/lib/isolation'

const c: IsolationChoices = {
  available: ['container'],
  unavailable: [
    { isolation: 'kvm', reason: '没有 /dev/kvm' },
    { isolation: 'gvisor', reason: '已有虚拟机或容器可用，新实例不再使用 gVisor' },
  ],
}

describe('isolation text', () => {
  it('labels and lines', () => {
    expect(isolationLabel(undefined)).toBe('gVisor')
    expect(isolationLabel('kvm')).toBe('虚拟机')
    expect(availableLine(c)).toBe('可用：容器')
    expect(unavailableLines(c)).toEqual(['虚拟机：没有 /dev/kvm'])
  })
  it('keeps the current choice when editing', () => {
    expect(selectable(c, 'gvisor', true)).toEqual(['gvisor', 'container'])
    expect(selectable(c, 'gvisor', false)).toEqual(['container'])
  })
})

describe('gVisor 迁移提示', () => {
  it('说明改在哪里、何时生效', async () => {
    const { GVISOR_HINT } = await import('@/lib/isolation')
    expect(GVISOR_HINT).toContain('设置')
    expect(GVISOR_HINT).toContain('重建后生效')
  })
})
