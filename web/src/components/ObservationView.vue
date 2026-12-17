<script setup lang="ts">
// 一段观察：stdout、stderr、退出码。超长输出显示首尾与总长度，可按作业输出分页读全文（A40）。
import { computed, ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { ObservationItem } from '@/api/types'
import { bytes } from '@/lib/format'

const props = defineProps<{ item: ObservationItem; instanceId: string }>()

const full = ref<{ stdout: string; stderr: string } | null>(null)
const loading = ref(false)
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
      for (const b of page.blocks) {
        if (b.stream === 'stderr') stderr += b.data
        else stdout += b.data
      }
      if (page.blocks.length === 0 || page.next_after === null) break
      after = page.next_after
    }
    full.value = { stdout, stderr }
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
        <pre class="out">{{ item.stdout }}</pre>
        <template v-if="item.stdout_tail">
          <p class="gap muted">… 中间省略，共 {{ bytes(item.stdout_total) }} …</p>
          <pre class="out">{{ item.stdout_tail }}</pre>
        </template>
      </template>
      <template v-if="item.stderr || item.stderr_tail">
        <pre class="out err">{{ item.stderr }}</pre>
        <template v-if="item.stderr_tail">
          <p class="gap muted">… 中间省略，共 {{ bytes(item.stderr_total) }} …</p>
          <pre class="out err">{{ item.stderr_tail }}</pre>
        </template>
      </template>
    </template>
    <div class="meta">
      <span v-if="result" class="tag" :class="result.bad ? 'red' : 'green'">{{ result.text }}</span>
      <span v-if="item.truncated && !full" class="tag yellow">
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
