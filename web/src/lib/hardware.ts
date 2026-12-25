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

/** GPIO 启用参数的一行说明。 */
export function gpioParams(p: Record<string, unknown>): string {
  const parts = [p.direction === 'out' ? '输出' : '输入']
  if (p.active_low) parts.push('反转')
  const bias: Record<string, string> = { 'pull-up': '上拉', 'pull-down': '下拉', disabled: '不上下拉' }
  if (typeof p.bias === 'string' && bias[p.bias]) parts.push(bias[p.bias])
  if (p.direction === 'out') parts.push(`安全值 ${p.safe ?? 0}`, `断开 ${p.grace_secs ?? 10} 秒后置安全值`)
  return parts.join(' · ')
}

/** 最近操作的一行说明。 */
export function opText(op: { op: string; value: number }): string {
  if (op.op === 'safe') return `置安全值 ${op.value}`
  if (op.op === 'direction') return op.value === 1 ? '设为输出' : '设为输入'
  return `写 ${op.value}`
}

/** I²C 地址：十六进制（0x44）或十进制，范围 0x08–0x77。 */
export function parseAddress(s: string): number | null {
  const t = s.trim().toLowerCase()
  const n = t.startsWith('0x') ? Number.parseInt(t.slice(2), 16) : Number.parseInt(t, 10)
  if (!/^(0x[0-9a-f]{1,2}|[0-9]{1,3})$/.test(t) || Number.isNaN(n)) return null
  return n >= 0x08 && n <= 0x77 ? n : null
}
