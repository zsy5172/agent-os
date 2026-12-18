import { describe, expect, it } from 'vitest'
import { deliveryHint, isRunning, needsAttention, stateInfo } from '@/lib/states'

describe('状态文字', () => {
  it('已知状态有文字和颜色，未知状态原样显示', () => {
    expect(stateInfo('waiting')).toMatchObject({ label: '运行中 · 等待事件', tone: 'green' })
    expect(stateInfo('paused').tone).toBe('orange')
    expect(stateInfo('weird')).toMatchObject({ label: 'weird', tone: 'gray' })
  })
  it('运行中与需要处理', () => {
    expect(isRunning('thinking')).toBe(true)
    expect(isRunning('stopped')).toBe(false)
    expect(needsAttention('error')).toBe(true)
    expect(needsAttention('waiting')).toBe(false)
  })
  it('发消息提示随状态与后端变化', () => {
    expect(deliveryHint('waiting', 'native', true)).toContain('唤醒')
    expect(deliveryHint('thinking', 'native', true)).toContain('取消当前生成')
    expect(deliveryHint('executing', 'native', true)).toContain('宽限期')
    expect(deliveryHint('thinking', 'codex', true)).toContain('排队')
    expect(deliveryHint('waiting', 'native', false)).toContain('启动后送达')
  })
})
