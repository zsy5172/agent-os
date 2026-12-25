import { describe, expect, it } from 'vitest'
import type { HardwareDevice } from '@/api/types'
import { deviceState, grantText, hasNet, interfaceLine, validName } from '@/lib/hardware'

const dev = (over: Partial<HardwareDevice> = {}): HardwareDevice => ({
  id: 'usb-1',
  kind: 'usb',
  label: 'USB 串口',
  detail: '插口 1-1',
  by_port: false,
  interfaces: [{ number: 0, class: 'ff', subclass: '00', protocol: '00', driver: 'ftdi_sio', nodes: ['ttyUSB0'], net: false }],
  state: 'free',
  supported: true,
  enabled: null,
  ...over,
})

describe('硬件', () => {
  it('名称规则', () => {
    for (const ok of ['meter', 'a', 'pump-1']) expect(validName(ok)).toBe(true)
    for (const bad of ['', '-a', 'a-', 'Meter', 'a_b', 'a'.repeat(33)]) expect(validName(bad)).toBe(false)
  })
  it('状态文字', () => {
    expect(deviceState(dev())).toBe('未启用')
    expect(deviceState(dev({ state: 'host', reason: '系统控制台' }))).toBe('宿主在用')
    expect(deviceState(dev({ supported: false }))).toBe('本版本尚未支持')
  })
  it('接口和网卡', () => {
    expect(hasNet(dev())).toBe(false)
    expect(interfaceLine(dev())[0]).toContain('ttyUSB0')
  })
  it('授权文字', () => {
    const h = {
      id: 'hw-1', node_id: 'local', key: 'usb-1', kind: 'usb' as const, name: 'meter', params: {},
      label: 'USB 串口', detail: '', enabled_at: '', enabled_by: '',
      grant: { instance: 'i', name: '日报', granted_by: 'admin', granted_at: '', revoke_pending: true },
    }
    expect(grantText(h)).toContain('待节点确认')
    expect(grantText({ ...h, grant: null })).toBe('—')
  })
})
