<script setup lang="ts">
import { computed } from 'vue'
import { renderMarkdown } from '@/lib/markdown'

const props = defineProps<{ source: string }>()
// markdown-it 已关闭原始 HTML，渲染结果只含它生成的标签。
const html = computed(() => renderMarkdown(props.source))
</script>

<template>
  <!-- eslint-disable-next-line vue/no-v-html -->
  <div class="md" v-html="html" />
</template>

<style scoped>
.md :deep(p) {
  margin: 0 0 6px;
}
.md :deep(p:last-child) {
  margin-bottom: 0;
}
.md :deep(pre) {
  background: var(--bg-sunken);
  padding: 8px;
  border-radius: 4px;
  overflow: auto;
}
.md :deep(code) {
  background: var(--bg-sunken);
  padding: 0 3px;
  border-radius: 3px;
}
.md :deep(pre code) {
  padding: 0;
  background: none;
}
.md :deep(ul),
.md :deep(ol) {
  margin: 0 0 6px;
  padding-left: 20px;
}
.md :deep(table) {
  border-collapse: collapse;
}
.md :deep(td),
.md :deep(th) {
  border: 1px solid var(--border);
  padding: 2px 6px;
}
.md :deep(.md-image) {
  color: var(--text-faint);
}
.md :deep(blockquote) {
  margin: 0 0 6px;
  padding-left: 8px;
  border-left: 3px solid var(--border-strong);
  color: var(--text-soft);
}
</style>
