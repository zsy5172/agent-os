<script setup lang="ts">
// Codex 主后端一个回合的执行过程：默认折叠，展开后列出命令、输出和过程文字。
// 正在进行的回合（live）标题上显示最近的动作，每 3 秒更新。
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { api } from '@/api'
import type { BackendEvent, BackendTurnItem } from '@/api/types'
import { errorText } from '@/api/client'
import { clock } from '@/lib/format'
import { turnText } from '@/lib/timeline'
import MarkdownBody from './MarkdownBody.vue'

const props = defineProps<{
  instanceId: string
  session: number
  request: number
  item?: BackendTurnItem
  live?: boolean
}>()

const open = ref(false)
const events = ref<BackendEvent[]>([])
const error = ref<string | null>(null)
let loaded = false
let loading = false
let timer: ReturnType<typeof setInterval> | null = null

async function load() {
  if (loading) return
  loading = true
  try {
    for (;;) {
      const after = events.value[events.value.length - 1]?.seq ?? 0
      const r = await api.backendEvents(props.instanceId, props.session, props.request, after)
      events.value = [...events.value, ...r.items]
      if (r.items.length < 200) break
    }
    loaded = true
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  } finally {
    loading = false
  }
}

const steps = computed(() =>
  events.value.filter((e) => {
    const c = e.content
    if (e.kind === 'started' || !c) return false
    if (e.kind === 'output') return c.phase !== 'final_answer'
    return !(e.kind === 'progress' && c.type === 'reasoning')
  }),
)

const LABEL: Record<string, string> = {
  fileChange: '修改文件',
  webSearch: '搜索网页',
  imageView: '查看图片',
  contextCompaction: '压缩较早的上下文',
}
function stepLabel(e: BackendEvent): string {
  if (e.kind === 'retry') return `正在重试：${e.content?.message ?? ''}`
  if (e.kind === 'error') return `出错：${e.content?.message ?? ''}`
  const t = e.content?.type ?? e.kind
  return LABEL[t] ?? t
}

/** Codex 把命令包在 `/bin/bash -lc "…"` 里，只显示里面的部分。 */
function command(c: string): string {
  const m = /^\/bin\/bash -lc (['"]?)([\s\S]*)\1$/.exec(c)
  if (!m) return c
  return m[1] === '"' ? m[2]!.replace(/\\(["\\$`])/g, '$1') : m[2]!
}

const head = computed(() => {
  if (props.item) return turnText(props.item)
  const last = steps.value[steps.value.length - 1]
  if (!last) return '进行中'
  const c = last.content
  const t = c?.command ? command(c.command) : (c?.text ?? stepLabel(last))
  return `进行中 · ${t.split('\n')[0]!.slice(0, 80)}`
})
const bad = computed(() => !!props.item && props.item.phase !== 'completed')

watch(open, (v) => v && !loaded && void load())
watch(
  () => props.live,
  (v) => {
    if (timer) clearInterval(timer)
    timer = null
    if (v) {
      void load()
      timer = setInterval(() => void load(), 3000)
    }
  },
  { immediate: true },
)
onBeforeUnmount(() => timer && clearInterval(timer))
</script>

<template>
  <section class="turn">
    <button type="button" class="turn-head" :aria-expanded="open" @click="open = !open">
      <span class="caret" aria-hidden="true">{{ open ? '▾' : '▸' }}</span>
      <span class="title">Codex 执行过程 · {{ head }}</span>
      <span v-if="bad" class="tag red">{{ item!.phase === 'interrupted' ? '中断' : '注意' }}</span>
      <span class="spacer" />
      <span v-if="item" class="muted time">{{ clock(item.at) }}</span>
    </button>
    <div v-if="open" class="turn-body">
      <p v-if="error" class="error">{{ error }}</p>
      <p v-else-if="!steps.length" class="muted">没有运行命令。</p>
      <div v-for="e in steps" :key="e.seq" class="step">
        <template v-if="e.content?.command">
          <pre class="cmd">{{ command(e.content.command) }}</pre>
          <pre v-if="e.content.output" class="out">{{ e.content.output }}</pre>
          <p v-if="e.content.exit_code" class="muted small">退出码 {{ e.content.exit_code }}</p>
        </template>
        <MarkdownBody v-else-if="e.kind === 'output'" :source="e.content?.text ?? ''" />
        <p v-else class="muted small">{{ stepLabel(e) }}</p>
      </div>
    </div>
    <div v-if="item?.final_answer && !item.delivered" class="turn-body unsent">
      <MarkdownBody :source="item.final_answer" />
    </div>
  </section>
</template>

<style scoped>
.turn {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--surface);
  max-width: 100%;
}
.turn-head {
  display: flex;
  width: 100%;
  align-items: center;
  gap: 8px;
  background: none;
  border: none;
  font: inherit;
  color: var(--text-soft);
  padding: 6px 10px;
  cursor: pointer;
  text-align: left;
}
.title {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.time,
.small {
  font-size: 12px;
}
.turn-body {
  border-top: 1px solid var(--border);
  padding: 8px 10px;
}
.unsent {
  color: var(--text-soft);
}
.step + .step {
  margin-top: 10px;
}
.step p {
  margin: 2px 0 0;
}
.cmd,
.out {
  margin: 0;
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-mono);
  font-size: 13px;
  padding: 6px 8px;
  max-height: 24rem;
  overflow: auto;
}
.cmd {
  background: var(--term-bg);
  color: var(--term-text);
  border-radius: 4px 4px 0 0;
}
.out {
  background: var(--bg-sunken);
  border-radius: 0 0 4px 4px;
}
</style>
