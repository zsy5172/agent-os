<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { AuditEntry } from '@/api/types'
import { dateTime } from '@/lib/format'
import { useInstances } from '@/stores/instances'

const PAGE = 100
const store = useInstances()
const items = ref<AuditEntry[]>([])
const more = ref(false)
const loading = ref(false)
const error = ref<string | null>(null)

const RESULTS: Record<string, string> = {
  success: '成功',
  failure: '失败',
  accepted: '已受理',
  denied: '拒绝',
}

async function load(reset = false) {
  loading.value = true
  try {
    const before = reset ? undefined : items.value.at(-1)?.id
    const page = (await api.audit(before)).items
    items.value = reset ? page : items.value.concat(page)
    more.value = page.length >= PAGE
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  } finally {
    loading.value = false
  }
}

function instanceName(id: string | null): string {
  if (!id) return '—'
  return store.items.find((i) => i.id === id)?.name ?? id
}

function detailText(d: Record<string, unknown> | null): string {
  if (!d || !Object.keys(d).length) return ''
  return Object.entries(d)
    .map(([k, v]) => `${k}=${typeof v === 'string' ? v : JSON.stringify(v)}`)
    .join(' ')
}

onMounted(() => void load(true))
</script>

<template>
  <div class="page audit">
    <div class="row">
      <h1>审计记录</h1>
      <span class="spacer" />
      <button type="button" class="btn" :disabled="loading" @click="load(true)">刷新</button>
    </div>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    <p v-if="!items.length && !loading" class="muted">没有审计记录。</p>
    <table data-mobile="cards" v-else class="data">
      <thead>
        <tr><th>时间</th><th>操作者</th><th>动作</th><th>实例</th><th>结果</th><th>详情</th></tr>
      </thead>
      <tbody>
        <tr v-for="e in items" :key="e.id">
          <td data-label="时间" class="nowrap">{{ dateTime(e.at) }}</td>
          <td data-label="操作者">
            {{ e.actor }}
            <div v-if="e.source_addr" class="muted small mono">{{ e.source_addr }}</div>
          </td>
          <td data-label="动作" class="mono">{{ e.action }}</td>
          <td data-label="实例">{{ instanceName(e.instance_id) }}</td>
          <td data-label="结果">
            <span class="tag" :class="e.result === 'failure' || e.result === 'denied' ? 'red' : ''">
              {{ RESULTS[e.result] ?? e.result }}
            </span>
          </td>
          <td data-label="详情" class="mono small detail">{{ detailText(e.detail) }}</td>
        </tr>
      </tbody>
    </table>
    <div v-if="more" class="row more">
      <button type="button" class="btn" :disabled="loading" @click="load()">加载更早的记录</button>
    </div>
  </div>
</template>

<style scoped>
h1 {
  font-size: 20px;
}
.nowrap {
  white-space: nowrap;
}
.small {
  font-size: 12px;
}
.detail {
  word-break: break-all;
  max-width: 420px;
}
.more {
  justify-content: center;
  margin-top: 12px;
}
</style>
