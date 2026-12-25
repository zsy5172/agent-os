// 实例运行方式的文字（25，docs/implementation/isolation.md）。

import type { Isolation, IsolationChoices } from '@/api/types'

export const ISOLATION_LABELS: Record<Isolation, string> = {
  kvm: '虚拟机',
  container: '容器',
  gvisor: 'gVisor',
}

export const ISOLATION_HINTS: Record<Isolation, string> = {
  kvm: '独立内核，隔离最强，每个实例约 150 MiB 起',
  container: '与宿主共用内核，每个实例约 30 MiB 起',
  gvisor: '迁移期间保留，之后的版本移除',
}

/** 迁移提示（25）。 */
export const GVISOR_HINT = '仍在使用 gVisor，可在设置里改为虚拟机或容器，重建后生效'

export function isolationLabel(i: string | null | undefined): string {
  if (!i) return ISOLATION_LABELS.gvisor
  return ISOLATION_LABELS[i as Isolation] ?? i
}

/** 节点的运行方式一行，如“可用：虚拟机、容器”。 */
export function availableLine(c: IsolationChoices | undefined): string {
  if (!c || !c.available.length) return '没有可用的运行方式'
  return `可用：${c.available.map(isolationLabel).join('、')}`
}

/** 不可用方式的原因，gVisor 退役的说明不列出。 */
export function unavailableLines(c: IsolationChoices | undefined): string[] {
  if (!c) return []
  return c.unavailable
    .filter((u) => u.isolation !== 'gvisor' || !c.available.length)
    .map((u) => `${isolationLabel(u.isolation)}：${u.reason}`)
}

/** 编辑时可选的方式：节点可用的方式，加上实例当前的方式。 */
export function selectable(c: IsolationChoices | undefined, current: Isolation | undefined, editing: boolean): Isolation[] {
  const list = [...(c?.available ?? [])]
  if (editing && current && !list.includes(current)) list.unshift(current)
  return list
}
