import { describe, expect, it } from 'vitest'
import { mount } from '@vue/test-utils'
import CodeEditor from '@/components/CodeEditor.vue'
import MergeEditor from '@/components/MergeEditor.vue'

// 管理端的内容安全策略是 style-src 'self'：编辑器不能往文档里插入 <style>，
// 要挂在 shadow root 中（浏览器里改用可构造样式表）。
describe('CodeMirror 挂在 shadow root 中', () => {
  it('CodeEditor 不往文档 head 插入样式', () => {
    const before = document.head.querySelectorAll('style').length
    const w = mount(CodeEditor, { props: { modelValue: '# 标题', label: 'AGENTS.md 内容' }, attachTo: document.body })
    const host = w.element as HTMLElement
    expect(host.shadowRoot?.querySelector('.cm-editor')).toBeTruthy()
    expect(host.shadowRoot?.querySelector('[aria-label="AGENTS.md 内容"]')).toBeTruthy()
    expect(document.head.querySelectorAll('style').length).toBe(before)
    w.unmount()
  })

  it('MergeEditor 不往文档 head 插入样式', () => {
    const before = document.head.querySelectorAll('style').length
    const w = mount(MergeEditor, { props: { current: 'a\n', mine: 'b\n' }, attachTo: document.body })
    const host = w.element.querySelector('.merge-host') as HTMLElement
    expect(host.shadowRoot?.querySelector('.cm-mergeView')).toBeTruthy()
    expect(document.head.querySelectorAll('style').length).toBe(before)
    w.unmount()
  })
})
