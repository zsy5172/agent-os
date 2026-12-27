import { describe, expect, it } from 'vitest'
import type { ImAttachment } from '@/api/types'
import { attachmentLine, attachmentUrl, canDownload, fileName, isThumb, mediaKind } from '@/lib/imAttachments'

const att = (p: Partial<ImAttachment>): ImAttachment => ({
  idx: 1,
  kind: '图片',
  name: '1.png',
  digest: 'd'.repeat(64),
  path: '/workspace/inbox/m1/1.png',
  state: 'written',
  note: null,
  mime: 'image/png',
  size: 2048,
  ...p,
})

describe('即时消息来信的附件', () => {
  it('只有存好的四种图片显示缩略图', () => {
    for (const mime of ['image/png', 'image/jpeg', 'image/gif', 'image/webp']) expect(isThumb(att({ mime }))).toBe(true)
    expect(isThumb(att({ mime: 'image/svg+xml' }))).toBe(false)
    expect(isThumb(att({ mime: 'application/pdf', kind: '文件' }))).toBe(false)
    expect(isThumb(att({ state: 'failed', digest: null }))).toBe(false)
  })

  it('存好的其他文件可下载，失败的不可', () => {
    expect(canDownload(att({ mime: 'text/plain' }))).toBe(true)
    expect(canDownload(att({ state: 'stored' }))).toBe(true)
    const failed = att({ state: 'write_failed', path: null, note: '空间不足' })
    expect(canDownload(failed)).toBe(true)
    expect(isThumb(failed)).toBe(false)
    expect(attachmentLine(failed, String)).toContain('空间不足')
    expect(canDownload(att({ state: 'failed', digest: null }))).toBe(false)
  })

  it('说明行与地址', () => {
    expect(attachmentLine(att({}), (n) => `${n}B`)).toBe('1.png · 图片 · 2048B')
    expect(attachmentLine(att({ name: null, size: null }), String)).toBe('附件 1 · 图片')
    expect(attachmentLine(att({ state: 'failed', note: '下载地址已过期' }), String)).toBe('下载地址已过期（图片）')
    expect(attachmentUrl('i/1', 'ab')).toBe('/api/instances/i%2F1/attachments/ab')
  })

  it('agent attach 的附件：图片缩略图、音频播放、PDF 只下载', () => {
    expect(mediaKind({ mime: 'image/jpeg' })).toBe('image')
    expect(mediaKind({ mime: 'audio/mpeg' })).toBe('audio')
    expect(mediaKind({ mime: 'application/pdf' })).toBe('file')
    expect(fileName('/workspace/inbox/m42/合同.pdf')).toBe('合同.pdf')
    expect(fileName('a.pdf')).toBe('a.pdf')
  })
})
