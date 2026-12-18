<script setup lang="ts">
// 保存冲突时的左右对比：左侧是磁盘上的当前内容（只读），右侧是管理员的修改。
import { onBeforeUnmount, onMounted, ref } from 'vue'
import { MergeView } from '@codemirror/merge'
import { basicSetup } from 'codemirror'
import { EditorState } from '@codemirror/state'
import { EditorView } from '@codemirror/view'
import { markdown } from '@codemirror/lang-markdown'
import { editorTheme } from '@/lib/cmTheme'
import { shadowMount } from '@/lib/shadowMount'

const props = defineProps<{ current: string; mine: string }>()
const emit = defineEmits<{ 'update:mine': [string] }>()
const host = ref<HTMLDivElement | null>(null)
let mv: MergeView | null = null

onMounted(() => {
  const { root, parent } = shadowMount(host.value!)
  parent.style.display = 'block'
  mv = new MergeView({
    parent,
    root,
    a: {
      doc: props.current,
      extensions: [
        basicSetup,
        editorTheme,
        markdown(),
        EditorView.lineWrapping,
        EditorState.readOnly.of(true),
        EditorView.editable.of(false),
        EditorView.contentAttributes.of({ 'aria-label': '磁盘上的当前内容' }),
      ],
    },
    b: {
      doc: props.mine,
      extensions: [
        basicSetup,
        editorTheme,
        markdown(),
        EditorView.lineWrapping,
        EditorView.contentAttributes.of({ 'aria-label': '你的修改' }),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) emit('update:mine', u.state.doc.toString())
        }),
      ],
    },
    revertControls: 'a-to-b',
    highlightChanges: true,
    gutter: true,
  })
})

onBeforeUnmount(() => mv?.destroy())
</script>

<template>
  <div class="merge">
    <div class="labels"><span>磁盘上的当前内容</span><span>你的修改</span></div>
    <div ref="host" class="merge-host" />
  </div>
</template>

<style scoped>
.merge {
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  overflow: hidden;
}
.labels {
  display: grid;
  grid-template-columns: 1fr 1fr;
  background: var(--bg-soft);
  border-bottom: 1px solid var(--border);
  font-size: 12px;
  color: var(--text-soft);
}
.labels span {
  padding: 4px 8px;
}
.merge-host {
  max-height: 60vh;
  overflow: auto;
}
</style>
