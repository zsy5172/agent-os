// CodeMirror 的配色引用页面的 CSS 变量，跟随浅色与深色主题。

import { EditorView } from '@codemirror/view'

export const editorTheme = EditorView.theme({
  '&': {
    backgroundColor: 'var(--surface)',
    color: 'var(--text)',
    fontSize: '13px',
    height: '100%',
    flex: '1',
    minWidth: '0',
  },
  '.cm-scroller': { fontFamily: 'var(--font-mono)', lineHeight: '1.55' },
  '.cm-content': { caretColor: 'var(--text)' },
  '.cm-gutters': {
    backgroundColor: 'var(--bg-soft)',
    color: 'var(--text-faint)',
    borderRight: '1px solid var(--border)',
  },
  '.cm-activeLine': { backgroundColor: 'transparent' },
  '.cm-activeLineGutter': { backgroundColor: 'var(--bg-sunken)' },
  '&.cm-focused .cm-selectionBackground, .cm-selectionBackground, ::selection': {
    backgroundColor: 'var(--bubble-me)',
  },
  '&.cm-focused': { outline: 'none' },
  '.cm-truncated': { backgroundColor: 'var(--mark-truncated)' },
  '.cm-mergeView .cm-changedLine, .cm-changedLine': { backgroundColor: 'var(--tone-yellow-bg)' },
  '.cm-deletedChunk': { backgroundColor: 'var(--tone-red-bg)' },
})
