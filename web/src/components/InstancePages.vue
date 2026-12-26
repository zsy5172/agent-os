<script setup lang="ts">
import { ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { InstancePort } from '@/api/types'
import { pageUrl } from '@/lib/pages'

// 实例用 `agent port open` 申请的网页。

const props = defineProps<{ instance: string; ports: InstancePort[] }>()
const emit = defineEmits<{ changed: [] }>()
const busy = ref<number | null>(null)
const error = ref<string | null>(null)

async function close(p: InstancePort) {
  if (!window.confirm(`收回 ${p.name || `端口 ${p.target}`} 的网址？正在打开的页面会断开。`)) return
  busy.value = p.target
  error.value = null
  try {
    await api.closePort(props.instance, p.target)
    emit('changed')
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
</script>

<template>
  <section class="card">
    <h2>网页</h2>
    <p v-if="error" class="error" role="alert">{{ error }}</p>
    <p v-if="!ports.length" class="muted">还没有。Agent 用 <code>agent port open</code> 申请网址后列在这里。</p>
    <table v-else data-mobile="cards" class="data">
      <thead><tr><th>名称</th><th>网址</th><th>实例端口</th><th></th></tr></thead>
      <tbody>
        <tr v-for="p in ports" :key="p.port">
          <td data-label="名称">{{ p.name || '—' }}</td>
          <td data-label="网址">
            <a :href="pageUrl(p.port)" target="_blank" rel="noopener">{{ pageUrl(p.port) }}</a>
            <span v-if="!p.listening" class="tag red" title="端口可能被别的程序占用，原因见 Main 的日志">没有监听</span>
          </td>
          <td data-label="实例端口">{{ p.target }}</td>
          <td>
            <button type="button" class="btn small" :disabled="busy !== null" @click="close(p)">收回</button>
          </td>
        </tr>
      </tbody>
    </table>
  </section>
</template>

<style scoped>
.error {
  color: var(--danger);
}
</style>
