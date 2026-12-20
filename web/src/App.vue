<script setup lang="ts">
import { onBeforeUnmount } from 'vue'
import { useRouter } from 'vue-router'
import { onUnauthorized } from './api/client'
import { pwa } from './lib/pwa'
import { useSession } from './stores/session'

const { updateReady } = pwa
const router = useRouter()
const session = useSession()

// 任何接口返回 401 时清除登录状态并跳到登录页。
const off = onUnauthorized(() => {
  session.clear()
  const cur = router.currentRoute.value
  if (cur.name !== 'login') void router.push({ name: 'login', query: { next: cur.fullPath } })
})
onBeforeUnmount(off)
</script>

<template>
  <RouterView />
  <aside v-if="updateReady" role="status" class="banner pwa-update">
    管理页已更新。保存当前编辑后再刷新。
    <button type="button" class="btn small" @click="pwa.update()">切换并刷新</button>
  </aside>
</template>

<style scoped>
.pwa-update {
  position: fixed; inset-inline: max(12px, env(safe-area-inset-left)) max(12px, env(safe-area-inset-right));
  bottom: max(12px, env(safe-area-inset-bottom)); z-index: 50; max-width: 400px;
}
</style>
