<script setup lang="ts">
// 一段观察：stdout、stderr、退出码。超长输出显示首尾与总长度，可按作业输出分页读全文（A40）。
import { computed, onBeforeUnmount, ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { JobOutput, ObservationItem } from '@/api/types'
import { bytes } from '@/lib/format'

const props = defineProps<{ item: ObservationItem; instanceId: string }>()

const full = ref<{ stdout: string; stderr: string } | null>(null)
const gaps = ref<JobOutput['gaps']>([])
const loading = ref(false)
let disposed = false
onBeforeUnmount(() => { disposed = true })

// 观察的片段来自原始字符串，与服务端 render::escape 保持一致。分页输出已带 terminal。
function escapePreview(text: string) {
  return text.replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, c => {
    const n = c.charCodeAt(0)
    if (n < 32) return '^' + String.fromCharCode(n + 64)
    if (n === 127) return '^?'
    return '<U+' + n.toString(16).toUpperCase().padStart(4, '0') + '>'
  })
}

const error = ref<string | null>(null)

const result = computed(() => {
  const o = props.item
  if (o.background) return { text: `转到后台：作业 ${o.job_id ?? '?'}（${o.background}）`, bad: false }
  if (o.exit !== null && o.exit !== undefined) return { text: `退出码 ${o.exit}`, bad: o.exit !== 0 }
  if (o.signal === 'unknown') return { text: '结果未知，重试前先确认影响', bad: true }
  if (o.signal) return { text: `被 ${o.signal} 终止`, bad: true }
  return null
})

const canLoadAll = computed(
  () => !!props.item.job_id && (props.item.display_truncated || props.item.truncated),
)

async function loadAll() {
  if (!props.item.job_id) return
  loading.value = true
  error.value = null
  try {
    let after: number | undefined
    let stdout = ''
    let stderr = ''
    for (let guard = 0; guard < 10000; guard++) {
      const page = await api.jobOutput(props.instanceId, props.item.job_id, after, 1000)
      if (disposed) return
      gaps.value = page.gaps
      for (const b of page.blocks) {
        if (b.stream === 'stderr') stderr += b.terminal
        else stdout += b.terminal
      }
      if (page.blocks.length < 1000 || page.next_after === null) break
      if (guard === 9999) throw new Error('输出过长，请在作业页分段查看。')
      after = page.next_after
    }
    if (stdout || stderr) full.value = { stdout, stderr }
    else error.value = '没有可读取的作业输出，保留原预览。'
  } catch (e) {
    error.value = errorText(e)
  } finally {
    loading.value = false
  }
}
</script>

<template>
  <div class="obs">
    <template v-if="full">
      <pre v-if="full.stdout" class="out">{{ full.stdout }}</pre>
      <pre v-if="full.stderr" class="out err">{{ full.stderr }}</pre>
    </template>
    <template v-else>
      <template v-if="item.stdout || item.stdout_tail">
        <pre class="out">{{ escapePreview(item.stdout) }}</pre>
        <template v-if="item.stdout_tail">
          <p class="gap muted">… 中间省略，共 {{ bytes(item.stdout_total) }} …</p>
          <pre class="out">{{ escapePreview(item.stdout_tail) }}</pre>
        </template>
      </template>
      <template v-if="item.stderr || item.stderr_tail">
        <pre class="out err">{{ escapePreview(item.stderr) }}</pre>
        <template v-if="item.stderr_tail">
          <p class="gap muted">… 中间省略，共 {{ bytes(item.stderr_total) }} …</p>
          <pre class="out err">{{ escapePreview(item.stderr_tail) }}</pre>
        </template>
      </template>
    </template>
    <p v-if="gaps.length" class="gap muted" role="status">
      输出不完整，未保存的块
      <template v-for="(g, i) in gaps" :key="g.from">{{ i ? '、' : '' }}{{ g.from }}–{{ g.to }}</template>
    </p>
    <div class="meta">
      <span v-if="result" class="tag" :class="result.bad ? 'red' : 'green'">{{ result.text }}</span>
      <span v-if="item.truncated && (!full || gaps.length)" class="tag yellow">
        已截断<template v-if="item.truncated_total">，共 {{ bytes(item.truncated_total) }}</template>
      </span>
      <button v-if="canLoadAll && !full" type="button" class="btn link" :disabled="loading" @click="loadAll">
        {{ loading ? '正在读取…' : '加载全部' }}
      </button>
      <span v-for="n in item.notes ?? []" :key="n" class="muted">{{ n }}</span>
      <span v-if="error" class="error">{{ error }}</span>
    </div>
  </div>
</template>

<style scoped>
.out {
  margin: 0;
  padding: 6px 8px;
  background: var(--bg-sunken);
  border-radius: 4px;
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 480px;
  overflow: auto;
}
.out.err {
  color: var(--tone-red);
}
.out + .out {
  margin-top: 4px;
}
.gap {
  margin: 2px 0;
  font-size: 12px;
}
.meta {
  display: flex;
  gap: 8px;
  align-items: center;
  margin-top: 4px;
  flex-wrap: wrap;
  font-size: 12px;
}
.error {
  color: var(--danger);
}
</style>
