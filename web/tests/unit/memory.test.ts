import { describe, expect, it } from 'vitest'
import type { MemoryEntryInfo } from '@/api/types'
import { entryTemplate, groupEntries, truncationOffset, validEntryName } from '@/lib/memory'

describe('条目名称', () => {
  it('只允许小写字母、数字和连字符', () => {
    expect(validEntryName('deploy-steps')).toBe(true)
    expect(validEntryName('a1')).toBe(true)
    for (const bad of ['', 'Deploy', 'a_b', '-a', 'a-', 'a--b', 'a b', '中文', 'a'.repeat(65)]) {
      expect(validEntryName(bad), bad).toBe(false)
    }
  })
  it('模板带 frontmatter', () => {
    expect(entryTemplate('x', 'user')).toBe('---\nname: x\ndescription: \ntype: user\n---\n\n')
  })
})

describe('快照截断位置', () => {
  it('不超出时为 null', () => {
    expect(truncationOffset('abc', 10)).toBeNull()
    expect(truncationOffset('a\nb\n', 100, 2)).toBeNull()
  })
  it('按 UTF-8 字节计算', () => {
    // “中”占 3 字节，上限 4 字节时第二个字被截断
    expect(truncationOffset('中中', 4)).toBe(1)
  })
  it('按行数计算', () => {
    expect(truncationOffset('a\nb\nc\n', 100, 2)).toBe(4)
  })
  it('代理对按完整字符处理', () => {
    expect(truncationOffset('😀😀', 4)).toBe(2)
  })
})

describe('条目分组', () => {
  const e = (name: string, type: string | null, m: string): MemoryEntryInfo => ({
    file: `entries/${name}`, name, filename: `${name}.md`, description: null, type, size: 1, modified_at: m, problem: null, editable: true,
  })
  it('按类型分组，未知类型归入未分类，组内按修改时间倒序', () => {
    const g = groupEntries([e('a', 'project', '1'), e('b', 'project', '2'), e('c', 'odd', '1'), e('d', 'user', '1')])
    expect(g.map((x) => x.label)).toEqual(['用户', '项目', '未分类'])
    expect(g[1]!.items.map((x) => x.name)).toEqual(['b', 'a'])
  })
})
