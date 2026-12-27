// 会话视图里的附件：即时消息来信带来的（22 的“附件”）和 `agent attach` 交给模型的（23）。
// 纯函数，单独测试。

import type { AttachmentItem, ImAttachment } from '@/api/types'

/** `agent attach` 的附件怎样显示：缩略图、播放控件，或只给下载链接。 */
export function mediaKind(a: Pick<AttachmentItem, 'mime'>): 'image' | 'audio' | 'file' {
  if (a.mime.startsWith('image/')) return 'image'
  return a.mime.startsWith('audio/') ? 'audio' : 'file'
}

/** 路径最后一段，用作下载的文件名。 */
export function fileName(path: string): string {
  return path.split('/').pop() || path
}

/** 只有这四种图片显示缩略图（im-entry.md“附件”），其他类型提供下载。 */
const THUMB = ['image/png', 'image/jpeg', 'image/gif', 'image/webp']

export function isThumb(a: ImAttachment): boolean {
  return canDownload(a) && a.state !== 'write_failed' && !!a.mime && THUMB.includes(a.mime)
}

export function canDownload(a: ImAttachment): boolean {
  // stored 是附件库入库，成功写入工作区后 API 返回 written。
  // 工作区写入失败也仍可从 Main 下载原件。
  return !!a.digest && ['stored', 'written', 'write_failed'].includes(a.state)
}

export function attachmentUrl(instanceId: string, digest: string): string {
  return `/api/instances/${encodeURIComponent(instanceId)}/attachments/${encodeURIComponent(digest)}`
}

/** 附件的一行说明：名称、类型和大小；没有保存成功时为原因。 */
export function attachmentLine(a: ImAttachment, size: (n: number) => string): string {
  if (!canDownload(a)) return `${a.note ?? '附件未能保存'}（${a.kind}）`
  const parts = [a.name ?? `附件 ${a.idx}`, a.kind]
  if (a.size != null) parts.push(size(a.size))
  if (a.state === 'write_failed') parts.push(a.note ?? '未能写入工作区')
  return parts.join(' · ')
}
