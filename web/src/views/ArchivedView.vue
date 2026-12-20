<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { useRouter } from 'vue-router'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { InstanceSummary } from '@/api/types'
import { dateTime } from '@/lib/format'
import { useInstances } from '@/stores/instances'

const store = useInstances()
const router = useRouter()
const items = ref<InstanceSummary[]>([])
const loaded = ref(false)
const busy = ref<string | null>(null)
const error = ref<string | null>(null)

async function load() {
  try {
    items.value = (await api.instances(true)).items.filter((i) => i.archived)
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  } finally {
    loaded.value = true
  }
}

async function unarchive(i: InstanceSummary) {
  busy.value = i.id
  error.value = null
  try {
    await api.unarchive(i.id)
    await store.refresh()
    await router.push({ name: 'overview', params: { id: i.id } })
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

onMounted(() => void load())
</script>

<template>
  <div class="page archived">
    <h1>已归档</h1>
    <p class="muted">归档的实例已停止并释放消息入口，工作区和会话记录保留。恢复后实例处于停用状态，需要时再启动。</p>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    <p v-if="loaded && !items.length" class="muted">没有已归档的实例。</p>
    <table data-mobile="cards" v-else-if="items.length" class="data">
      <thead>
        <tr><th>实例</th><th>简介</th><th>最近活动</th><th /></tr>
      </thead>
      <tbody>
        <tr v-for="i in items" :key="i.id">
          <td data-label="实例">
            {{ i.name }}
            <div class="muted small mono">{{ i.id }}</div>
          </td>
          <td data-label="简介">{{ i.description }}</td>
          <td data-label="最近活动">{{ i.last_activity_at ? dateTime(i.last_activity_at) : '—' }}</td>
          <td data-label="操作">
            <button type="button" class="btn small" :disabled="busy === i.id" @click="unarchive(i)">恢复</button>
          </td>
        </tr>
      </tbody>
    </table>
  </div>
</template>

<style scoped>
h1 {
  font-size: 20px;
}
.small {
  font-size: 12px;
}
</style>
