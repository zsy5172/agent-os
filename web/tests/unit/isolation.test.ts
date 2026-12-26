import { describe, expect, it } from 'vitest'
import type { IsolationChoices } from '@/api/types'
import { availableLine, isolationLabel, selectable, unavailableLines } from '@/lib/isolation'

const c: IsolationChoices = {
  available: ['container'],
  unavailable: [{ isolation: 'kvm', reason: '没有 /dev/kvm' }],
}

describe('isolation text', () => {
  it('labels and lines', () => {
    expect(isolationLabel('kvm')).toBe('虚拟机')
    expect(availableLine(c)).toBe('可用：容器')
    expect(unavailableLines(c)).toEqual(['虚拟机：没有 /dev/kvm'])
  })
  it('keeps the current choice when editing', () => {
    expect(selectable(c, 'kvm', true)).toEqual(['kvm', 'container'])
    expect(selectable(c, 'kvm', false)).toEqual(['container'])
  })
})
