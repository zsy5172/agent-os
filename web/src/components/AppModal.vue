<script setup lang="ts">
// 原生 <dialog>：打开时焦点移入，Esc 关闭，关闭后焦点回到触发按钮。
import { onMounted, ref, watch } from 'vue'

const props = withDefaults(defineProps<{ open: boolean; title: string; wide?: boolean }>(), {
  wide: false,
})
const emit = defineEmits<{ close: [] }>()
const el = ref<HTMLDialogElement | null>(null)
let opener: Element | null = null

function sync() {
  const d = el.value
  if (!d) return
  if (props.open && !d.open) {
    opener = document.activeElement
    if (typeof d.showModal === 'function') d.showModal()
    else d.setAttribute('open', '')
  } else if (!props.open && d.open) {
    if (typeof d.close === 'function') d.close()
    else d.removeAttribute('open')
    if (opener instanceof HTMLElement) opener.focus()
  }
}

watch(() => props.open, sync)
onMounted(sync)
</script>

<template>
  <dialog
    ref="el"
    class="modal"
    :class="{ wide }"
    :aria-label="title"
    @cancel.prevent="emit('close')"
  >
    <header class="modal-head">
      <h2>{{ title }}</h2>
      <button type="button" class="btn link" aria-label="关闭" @click="emit('close')">✕</button>
    </header>
    <div class="modal-body"><slot /></div>
    <footer v-if="$slots.footer" class="modal-foot"><slot name="footer" /></footer>
  </dialog>
</template>

<style scoped>
.modal {
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 0;
  width: min(480px, calc(100vw - 32px));
  background: var(--surface);
  color: var(--text);
  box-shadow: var(--shadow);
}
.modal.wide {
  width: min(960px, calc(100vw - 32px));
}
.modal::backdrop {
  background: rgba(0, 0, 0, 0.4);
}
.modal-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 12px 16px;
  border-bottom: 1px solid var(--border);
}
.modal-body {
  padding: 16px;
  max-height: 70vh;
  overflow: auto;
}
.modal-foot {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  padding: 12px 16px;
  border-top: 1px solid var(--border);
}
@media (max-width: 767px) {
  .modal, .modal.wide {
    width: 100vw; max-width: none; height: 100dvh; max-height: none; margin: 0; border-radius: 0;
  }
  .modal[open] { display: flex; flex-direction: column; }
  .modal-head { padding-top: max(12px, env(safe-area-inset-top)); }
  .modal-body { flex: 1; min-height: 0; max-height: none; }
  .modal-foot { padding-bottom: max(12px, env(safe-area-inset-bottom)); flex-wrap: wrap; }
  .modal .btn { min-height: 44px; }
}
</style>
