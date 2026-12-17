// 记忆页的辅助函数（15、16）。

import type { MemoryEntryInfo } from '@/api/types'

export const ENTRY_NAME = /^[a-z0-9]+(?:-[a-z0-9]+)*$/

export function validEntryName(name: string): boolean {
  return name.length > 0 && name.length <= 64 && ENTRY_NAME.test(name)
}

export const ENTRY_TYPES = ['user', 'feedback', 'project', 'reference'] as const

export const TYPE_LABELS: Record<string, string> = {
  user: '用户',
  feedback: '反馈与做法',
  project: '项目',
  reference: '参考',
}

export function entryTemplate(name: string, type = 'project'): string {
  return `---\nname: ${name}\ndescription: \ntype: ${type}\n---\n\n`
}

/** 按 type 分组，读不出类型的归入“未分类”，组内按修改时间倒序。 */
export function groupEntries(entries: MemoryEntryInfo[]): { type: string; label: string; items: MemoryEntryInfo[] }[] {
  const groups = new Map<string, MemoryEntryInfo[]>()
  for (const e of entries) {
    const t = e.type && (ENTRY_TYPES as readonly string[]).includes(e.type) ? e.type : ''
    const list = groups.get(t) ?? []
    list.push(e)
    groups.set(t, list)
  }
  const order = [...ENTRY_TYPES, '']
  return order
    .filter((t) => groups.has(t))
    .map((t) => ({
      type: t,
      label: t ? (TYPE_LABELS[t] ?? t) : '未分类',
      items: groups
        .get(t)!
        .slice()
        .sort((a, b) => (b.modified_at ?? '').localeCompare(a.modified_at ?? '')),
    }))
}

/**
 * 快照截断位置：返回第一个超出上限的字符下标（UTF-16），没有超出时返回 null。
 * maxLines 为行数上限，maxBytes 为 UTF-8 字节上限，取先到者。
 */
export function truncationOffset(text: string, maxBytes: number, maxLines?: number): number | null {
  const enc = new TextEncoder()
  let bytes = 0
  let lines = 0
  let i = 0
  for (const ch of text) {
    const n = enc.encode(ch).length
    if (bytes + n > maxBytes) return i
    bytes += n
    i += ch.length
    if (ch === '\n') {
      lines += 1
      if (maxLines !== undefined && lines >= maxLines && i < text.length) return i
    }
  }
  return null
}
