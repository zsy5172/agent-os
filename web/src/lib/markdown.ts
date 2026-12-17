// 来信和回复的 Markdown 渲染（16 的“显示安全”）：关闭原始 HTML，链接新窗口打开并带
// noopener noreferrer，不加载任何图片，只输出替代文字。

import MarkdownIt from 'markdown-it'

const md = new MarkdownIt({ html: false, linkify: true, breaks: true, typographer: false })

// 只允许 http、https 和 mailto 链接，其余（javascript:、data: 等）保持为纯文本。
const SAFE_LINK = /^(https?:|mailto:)/i
md.validateLink = (url: string) => SAFE_LINK.test(url.trim())

md.renderer.rules.link_open = (tokens, idx, options, _env, self) => {
  const t = tokens[idx]
  t.attrSet('target', '_blank')
  t.attrSet('rel', 'noopener noreferrer')
  return self.renderToken(tokens, idx, options)
}

md.renderer.rules.image = (tokens, idx) => {
  const t = tokens[idx]
  const alt = t.children ? t.children.map((c) => c.content).join('') : t.content
  return `<span class="md-image">[图片：${md.utils.escapeHtml(alt || '无说明')}]</span>`
}

export function renderMarkdown(src: string): string {
  return md.render(src)
}
