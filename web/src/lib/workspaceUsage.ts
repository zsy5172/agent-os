// 概览页“工作区用量”卡片的文字，见 docs/implementation/admin-frontend.md。

import type { WorkspaceUsage } from '@/api/types'
import { bytes, dateTime } from './format'

/** 占用空间。统计没有完成时加“以上”。 */
export function usageValue(u: WorkspaceUsage | null): string {
  if (!u) return '—'
  return u.partial ? `${bytes(u.bytes)} 以上` : bytes(u.bytes)
}

/** 小字：文件数、统计时间，有跳过的挂载点时注明。 */
export function usageNote(u: WorkspaceUsage | null): string {
  if (!u) return ''
  const parts = [`${u.files} 个文件`, `统计于 ${dateTime(u.measured_at).slice(11, 16)}`]
  if (u.skipped_mounts > 0) parts.push(`跳过 ${u.skipped_mounts} 个挂载点`)
  return parts.join(' · ')
}
