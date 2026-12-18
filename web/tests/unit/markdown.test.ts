import { describe, expect, it } from 'vitest'
import { renderMarkdown } from '@/lib/markdown'

describe('renderMarkdown', () => {
  it('原始 HTML 按文本显示', () => {
    const html = renderMarkdown('<script>alert(1)</script><img src=x onerror=alert(1)>')
    expect(html).not.toContain('<script')
    expect(html).not.toContain('<img')
    expect(html).toContain('&lt;script&gt;')
  })
  it('不生成 javascript: 链接', () => {
    const html = renderMarkdown('[x](javascript:alert(1)) [y](data:text/html,1)')
    expect(html).not.toMatch(/href="(javascript|data):/)
  })
  it('外部链接新窗口打开且不带来源', () => {
    const html = renderMarkdown('[a](https://example.com)')
    expect(html).toContain('href="https://example.com"')
    expect(html).toContain('target="_blank"')
    expect(html).toContain('rel="noopener noreferrer"')
  })
  it('图片只显示替代文字，不发请求', () => {
    const html = renderMarkdown('![图](https://example.com/a.png)')
    expect(html).not.toContain('<img')
    expect(html).toContain('[图片：图]')
  })
})
