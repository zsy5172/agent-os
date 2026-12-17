<script setup lang="ts">
import { onBeforeUnmount } from 'vue'
import { useRouter } from 'vue-router'
import { onUnauthorized } from './api/client'
import { useSession } from './stores/session'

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
</template>
