// 会话视图里即时消息来信的附件（22 的“附件”）。纯函数，单独测试。

import type { ImAttachment } from '@/api/types'

/** 只有这四种图片显示缩略图（im-entry.md“附件”），其他类型提供下载。 */
const THUMB = ['image/png', 'image/jpeg', 'image/gif', 'image/webp']

export function isThumb(a: ImAttachment): boolean {
  return a.state === 'stored' && !!a.digest && !!a.mime && THUMB.includes(a.mime)
}

export function canDownload(a: ImAttachment): boolean {
  return a.state === 'stored' && !!a.digest
}

export function attachmentUrl(instanceId: string, digest: string): string {
  return `/api/instances/${encodeURIComponent(instanceId)}/attachments/${encodeURIComponent(digest)}`
}

/** 附件的一行说明：名称、类型和大小；没有保存成功时为原因。 */
export function attachmentLine(a: ImAttachment, size: (n: number) => string): string {
  if (a.state !== 'stored') return `${a.note ?? '附件未能保存'}（${a.kind}）`
  const parts = [a.name ?? `附件 ${a.idx}`, a.kind]
  if (a.size != null) parts.push(size(a.size))
  return parts.join(' · ')
}
