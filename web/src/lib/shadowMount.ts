// CodeMirror 的样式由 style-mod 注入：挂在普通文档里时它插入 <style> 元素，会被 16 的
// 内容安全策略（style-src 'self'）拦下；挂在 shadow root 里时改用可构造样式表
// （adoptedStyleSheets），不受该限制。编辑器因此都挂在一个开放的 shadow root 中。
// CSS 变量会穿过 shadow 边界继承，配色仍跟随页面主题。

export interface ShadowMount {
  root: ShadowRoot
  parent: HTMLElement
}

export function shadowMount(host: HTMLElement): ShadowMount {
  const root = host.shadowRoot ?? host.attachShadow({ mode: 'open' })
  const parent = document.createElement('div')
  // 通过 CSSOM 设置样式，不属于内联样式属性，不受 style-src 限制。
  parent.style.display = 'flex'
  parent.style.flex = '1'
  parent.style.minWidth = '0'
  root.replaceChildren(parent)
  return { root, parent }
}
