<script setup lang="ts">
// CodeMirror 6 编辑器，挂在 shadow root 中，样式以可构造样式表注入（见 lib/shadowMount.ts）。
import { onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { EditorView, basicSetup } from 'codemirror'
import { Compartment, EditorState, RangeSetBuilder, StateEffect, StateField } from '@codemirror/state'
import { Decoration, type DecorationSet } from '@codemirror/view'
import { markdown } from '@codemirror/lang-markdown'
import { editorTheme } from '@/lib/cmTheme'
import { shadowMount } from '@/lib/shadowMount'

const props = withDefaults(
  defineProps<{
    modelValue: string
    readonly?: boolean
    language?: 'markdown' | 'plain'
    /** 从该字符下标起标出“快照中会被截断”的部分。 */
    markFrom?: number | null
    label: string
    minHeight?: string
  }>(),
  { readonly: false, language: 'markdown', markFrom: null, minHeight: '240px' },
)
const emit = defineEmits<{ 'update:modelValue': [string] }>()

const host = ref<HTMLDivElement | null>(null)
let view: EditorView | null = null
const readonlyComp = new Compartment()

const setMark = StateEffect.define<number | null>()
const truncatedMark = Decoration.mark({ class: 'cm-truncated' })
const markField = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(deco, tr) {
    deco = deco.map(tr.changes)
    for (const e of tr.effects) {
      if (e.is(setMark)) {
        const b = new RangeSetBuilder<Decoration>()
        const len = tr.state.doc.length
        if (e.value !== null && e.value < len) b.add(e.value, len, truncatedMark)
        deco = b.finish()
      }
    }
    return deco
  },
  provide: (f) => EditorView.decorations.from(f),
})

function readonlyExt(ro: boolean) {
  return [EditorState.readOnly.of(ro), EditorView.editable.of(!ro)]
}

onMounted(() => {
  const { root, parent } = shadowMount(host.value!)
  view = new EditorView({
    parent,
    root,
    state: EditorState.create({
      doc: props.modelValue,
      extensions: [
        basicSetup,
        editorTheme,
        EditorView.lineWrapping,
        props.language === 'markdown' ? markdown() : [],
        readonlyComp.of(readonlyExt(props.readonly)),
        markField,
        EditorView.contentAttributes.of({ 'aria-label': props.label }),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) emit('update:modelValue', u.state.doc.toString())
        }),
      ],
    }),
  })
  view.dispatch({ effects: setMark.of(props.markFrom) })
})

watch(
  () => props.modelValue,
  (v) => {
    if (view && v !== view.state.doc.toString()) {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: v } })
    }
  },
)
watch(
  () => props.readonly,
  (ro) => view?.dispatch({ effects: readonlyComp.reconfigure(readonlyExt(ro)) }),
)
watch(
  () => [props.markFrom, props.modelValue] as const,
  () => view?.dispatch({ effects: setMark.of(props.markFrom) }),
  { flush: 'post' },
)

onBeforeUnmount(() => view?.destroy())

defineExpose({ focus: () => view?.focus() })
</script>

<template>
  <div ref="host" class="code-editor" :style="{ minHeight }" />
</template>

<style scoped>
.code-editor {
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  overflow: hidden;
  display: flex;
}
</style>
