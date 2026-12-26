<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { useRoute } from 'vue-router'
import { mayOpen, openTarget } from '@/lib/pages'

// 实例的网页要求登录时转到这里；路由守卫确认已登录后，再转回那个网页。
const url = openTarget(useRoute().query)
const stuck = ref(false)

onMounted(() => {
  if (!url) return
  if (mayOpen(url)) location.replace(url)
  else stuck.value = true
})
</script>

<template>
  <main class="page stack">
    <p v-if="!url" class="banner error" role="alert">网址不完整，缺少端口。</p>
    <template v-else-if="stuck">
      <p class="banner error" role="alert">网页没有认出登录状态。请确认浏览器没有禁用 Cookie，再试一次。</p>
      <p><a :href="url">{{ url }}</a></p>
    </template>
    <p v-else class="muted">正在打开 {{ url }} …</p>
    <p v-if="!url || stuck"><RouterLink to="/">回到管理页</RouterLink></p>
  </main>
</template>
