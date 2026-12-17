<script setup lang="ts">
import { watch } from 'vue'
import { useRouter } from 'vue-router'
import { useInstances } from '@/stores/instances'

const store = useInstances()
const router = useRouter()

watch(
  () => store.list,
  (l) => {
    if (l && l.items.length > 0) void router.replace({ name: 'conversation', params: { id: l.items[0].id } })
  },
  { immediate: true },
)
</script>

<template>
  <div class="page empty">
    <div v-if="store.list && store.items.length === 0" class="card">
      <h1>还没有实例</h1>
      <p>新建一个实例，选好模型后启用。实例启动后，可以在会话页给它发消息。</p>
      <RouterLink class="btn primary" to="/new">新建实例</RouterLink>
    </div>
    <p v-else class="muted">正在读取实例…</p>
  </div>
</template>

<style scoped>
.empty {
  display: grid;
  place-items: center;
}
.card {
  max-width: 420px;
}
</style>
