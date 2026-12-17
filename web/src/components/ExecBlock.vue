<script setup lang="ts">
// 两次来信或回复之间的“执行过程”：默认折叠，展开后每段脚本带行号，输出跟在下面。
import { computed, ref } from 'vue'
import type { Block } from '@/lib/timeline'
import { clock } from '@/lib/format'
import ObservationView from './ObservationView.vue'

const props = defineProps<{ block: Extract<Block, { kind: 'exec' }>; instanceId: string }>()
const open = ref(false)

const summary = computed(() => {
  const b = props.block
  const parts = [`${b.scriptCount} 段脚本`]
  if (b.lastSignal === 'background') parts.push('最后一段转到后台')
  else if (b.lastExit !== null) parts.push(`最后退出码 ${b.lastExit}`)
  else if (b.lastSignal) parts.push(`最后被 ${b.lastSignal} 终止`)
  if (b.jobs.length) parts.push(`${b.jobs.length} 条作业事件`)
  return parts.join(' · ')
})
const bad = computed(() => (props.block.lastExit !== null && props.block.lastExit !== 0) || (!!props.block.lastSignal && props.block.lastSignal !== 'background'))

function lines(body: string): string[] {
  const l = body.split('\n')
  if (l.length > 1 && l[l.length - 1] === '') l.pop()
  return l
}

function jobText(j: Extract<Block, { kind: 'exec' }>['jobs'][number]): string {
  switch (j.event) {
    case 'started':
      return `作业 ${j.job_id} 开始${j.command ? `：${j.command}` : ''}`
    case 'cancelled':
      return `作业 ${j.job_id} 被管理员取消`
    case 'done':
      if (j.exit !== null && j.exit !== undefined) return `作业 ${j.job_id} 结束，退出码 ${j.exit}`
      if (j.signal) return `作业 ${j.job_id} 结束，被 ${j.signal} 终止`
      return `作业 ${j.job_id} 结束`
    default:
      return `作业 ${j.job_id} ${j.event}`
  }
}
</script>

<template>
  <section class="exec">
    <button type="button" class="exec-head" :aria-expanded="open" @click="open = !open">
      <span class="caret" aria-hidden="true">{{ open ? '▾' : '▸' }}</span>
      <span>执行过程 · {{ summary }}</span>
      <span v-if="bad" class="tag red">失败</span>
      <span class="spacer" />
      <span class="muted time">{{ clock(block.at) }}</span>
    </button>
    <div v-if="open" class="exec-body">
      <div v-for="(s, i) in block.steps" :key="s.script?.seq ?? `o${i}`" class="step">
        <ol v-if="s.script" class="script" :aria-label="`脚本 ${i + 1}`">
          <li v-for="(l, n) in lines(s.script.body)" :key="n"><code>{{ l }}</code></li>
        </ol>
        <ObservationView v-for="o in s.observations" :key="o.seq" :item="o" :instance-id="instanceId" />
      </div>
      <p v-for="j in block.jobs" :key="j.seq" class="job muted">{{ jobText(j) }}</p>
    </div>
  </section>
</template>

<style scoped>
.exec {
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--surface);
  max-width: 100%;
}
.exec-head {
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
.time {
  font-size: 12px;
}
.exec-body {
  border-top: 1px solid var(--border);
  padding: 8px 10px;
}
.step + .step {
  margin-top: 12px;
}
.script {
  margin: 0 0 4px;
  padding: 6px 8px 6px 44px;
  background: var(--term-bg);
  color: var(--term-text);
  border-radius: 4px;
  overflow: auto;
  counter-reset: none;
  font-family: var(--font-mono);
  font-size: 13px;
}
.script li {
  white-space: pre-wrap;
  word-break: break-word;
}
.script li::marker {
  color: #7d8590;
  font-size: 12px;
}
.script code {
  background: none;
  color: inherit;
}
.job {
  margin: 4px 0 0;
  font-size: 12px;
}
</style>
