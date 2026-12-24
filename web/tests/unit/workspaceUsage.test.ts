import { describe, expect, it } from 'vitest'
import type { WorkspaceUsage } from '@/api/types'
import { usageNote, usageValue } from '@/lib/workspaceUsage'

const base: WorkspaceUsage = {
  bytes: 3 * 1024 * 1024,
  files: 42,
  dirs: 5,
  measured_at: new Date(2026, 11, 25, 9, 7, 3).toISOString(),
  partial: false,
  skipped_mounts: 0,
}

describe('workspace usage card', () => {
  it('shows size, file count and time', () => {
    expect(usageValue(base)).toBe('3.0 MB')
    expect(usageNote(base)).toBe('42 个文件 · 统计于 09:07')
  })
  it('marks partial counts and skipped mounts', () => {
    const u = { ...base, partial: true, skipped_mounts: 2 }
    expect(usageValue(u)).toBe('3.0 MB 以上')
    expect(usageNote(u)).toBe('42 个文件 · 统计于 09:07 · 跳过 2 个挂载点')
  })
  it('falls back when unavailable', () => {
    expect(usageValue(null)).toBe('—')
    expect(usageNote(null)).toBe('')
  })
})
