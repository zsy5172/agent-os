import type { HardwareDevice, HardwareEnabled, HardwareKind } from '@/api/types'

// 硬件（24）的显示文字。

export const KIND_LABELS: Record<HardwareKind, string> = {
  usb: 'USB 设备',
  serial: '板载串口',
  i2c: 'I²C',
  gpio: 'GPIO',
}

/** 名称：小写字母、数字和连字符，1–32 个字符，不以连字符开头或结尾。 */
export function validName(n: string): boolean {
  return /^[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?$/.test(n)
}

/** 识别结果的状态文字。 */
export function deviceState(d: HardwareDevice): string {
  if (d.state === 'host') return '宿主在用'
  if (!d.supported) return '本版本尚未支持'
  if (!d.enabled) return '未启用'
  return d.enabled.grant ? '已授权' : '已启用'
}

/** 设备是否有网卡接口（启用时可勾选“允许网卡”）。 */
export function hasNet(d: HardwareDevice): boolean {
  return d.interfaces.some(i => i.net)
}

/** 接口的一行说明。 */
export function interfaceLine(d: HardwareDevice): string[] {
  return d.interfaces.map(i => {
    const parts = [`接口 ${i.number}`, `类 ${i.class}`]
    if (i.driver) parts.push(i.driver)
    if (i.nodes.length) parts.push(i.nodes.join(' '))
    if (i.net) parts.push('网卡')
    return parts.join(' · ')
  })
}

/** 授权的一行说明。 */
export function grantText(h: HardwareEnabled): string {
  if (!h.grant) return '—'
  return h.grant.revoke_pending ? `${h.grant.name}（收回待节点确认）` : h.grant.name
}
