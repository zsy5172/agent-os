// 实例列表：每 5 秒轮询，页面隐藏时停止（见 admin-frontend.md 的“实例列表与状态”）。

import { defineStore } from 'pinia'
import { computed, ref } from 'vue'
import { api } from '@/api'
import type { InstanceList, InstanceSummary, Meta } from '@/api/types'

const POLL_MS = 5000

export const useInstances = defineStore('instances', () => {
  const list = ref<InstanceList | null>(null)
  const meta = ref<Meta | null>(null)
  const error = ref<string | null>(null)
  let timer: ReturnType<typeof setInterval> | null = null
  let inflight: Promise<void> | null = null

  const items = computed(() => list.value?.items ?? [])

  function refresh(): Promise<void> {
    if (inflight) return inflight
    inflight = api
      .instances()
      .then((l) => {
        list.value = l
        error.value = null
      })
      .catch((e: unknown) => {
        error.value = e instanceof Error ? e.message : String(e)
      })
      .finally(() => {
        inflight = null
      })
    return inflight
  }

  async function loadMeta(): Promise<Meta> {
    if (!meta.value) meta.value = await api.meta()
    return meta.value
  }

  /** 收到会话推送的 state 事件或操作结束时更新单个实例。 */
  function patch(s: InstanceSummary) {
    if (!list.value) return
    const i = list.value.items.findIndex((x) => x.id === s.id)
    if (i >= 0) list.value.items[i] = { ...list.value.items[i], ...s }
  }

  function onVisibility() {
    if (document.visibilityState === 'visible') {
      void refresh()
      startTimer()
    } else stopTimer()
  }

  function startTimer() {
    stopTimer()
    timer = setInterval(() => void refresh(), POLL_MS)
  }

  function stopTimer() {
    if (timer) clearInterval(timer)
    timer = null
  }

  function start() {
    void refresh()
    startTimer()
    document.addEventListener('visibilitychange', onVisibility)
  }

  function stop() {
    stopTimer()
    document.removeEventListener('visibilitychange', onVisibility)
  }

  return { list, items, meta, error, refresh, loadMeta, patch, start, stop }
})
