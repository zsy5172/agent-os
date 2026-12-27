// 会话记录：先读最近 200 项，再用 SSE 从 latest_seq 之后续读（见 admin-frontend.md）。

import { onBeforeUnmount, ref, shallowRef, watch, type Ref } from 'vue'
import { api } from '@/api'
import { ApiError } from '@/api/client'
import type { InstanceSummary, MessageOutItem, TimelineItem } from '@/api/types'
import { mergeItems } from './timeline'

const PAGE = 200
const RETRY_MS = 3000

export interface TimelineOptions {
  /** 推送的 state 事件。 */
  onState?: (s: InstanceSummary) => void
  /** 新项到达（不含向上分页）。 */
  onItems?: (items: TimelineItem[]) => void
  /** 连接被关闭且未登录时调用。 */
  onUnauthorized?: () => void
  /** 用于测试替换 EventSource。 */
  eventSource?: (url: string) => EventSource
}

export function useTimeline(id: Ref<string>, opts: TimelineOptions = {}) {
  const items = shallowRef<TimelineItem[]>([])
  const hasMore = ref(false)
  const loading = ref(false)
  const loadingOlder = ref(false)
  const error = ref<string | null>(null)
  const connected = ref(false)

  let es: EventSource | null = null
  let retry: ReturnType<typeof setTimeout> | null = null
  let generation = 0

  const maxSeq = () => (items.value.length ? items.value[items.value.length - 1].seq : 0)

  function add(incoming: TimelineItem[]) {
    items.value = mergeItems(items.value, incoming)
  }

  function close() {
    if (es) {
      es.close()
      es = null
    }
    if (retry) {
      clearTimeout(retry)
      retry = null
    }
    connected.value = false
  }

  function connect(after: number, gen: number) {
    close()
    const make = opts.eventSource ?? ((u: string) => new EventSource(u, { withCredentials: false }))
    const src = make(api.streamUrl(id.value, after))
    es = src
    src.addEventListener('open', () => {
      if (gen === generation) connected.value = true
    })
    src.addEventListener('item', (ev) => {
      if (gen !== generation) return
      const it = JSON.parse((ev as MessageEvent).data) as TimelineItem
      add([it])
      opts.onItems?.([it])
    })
    src.addEventListener('update', (ev) => {
      if (gen !== generation) return
      const u = JSON.parse((ev as MessageEvent).data) as Pick<MessageOutItem, 'seq' | 'status' | 'error_code'>
      const idx = items.value.findIndex((x) => x.seq === u.seq)
      if (idx >= 0 && items.value[idx].type === 'message.out') {
        const next = items.value.slice()
        next[idx] = { ...(next[idx] as MessageOutItem), status: u.status, error_code: u.error_code }
        items.value = next
      }
    })
    src.addEventListener('state', (ev) => {
      if (gen !== generation) return
      opts.onState?.(JSON.parse((ev as MessageEvent).data) as InstanceSummary)
    })
    src.addEventListener('error', () => {
      if (gen !== generation) return
      connected.value = false
      // 浏览器会自动带 Last-Event-ID 重连。连接被关闭（CLOSED）时由我们处理。
      if (src.readyState === 2) {
        src.close()
        retry = setTimeout(() => void reconnect(gen), RETRY_MS)
      }
    })
  }

  async function reconnect(gen: number) {
    if (gen !== generation) return
    try {
      const s = await api.session()
      if (!s.authenticated) {
        opts.onUnauthorized?.()
        return
      }
    } catch {
      // 网络问题：稍后再试。
    }
    if (gen === generation) connect(maxSeq(), gen)
  }

  async function load() {
    const gen = ++generation
    close()
    items.value = []
    hasMore.value = false
    loadingOlder.value = false
    error.value = null
    loading.value = true
    try {
      const page = await api.timeline(id.value, { limit: PAGE })
      if (gen !== generation) return
      items.value = page.items
      hasMore.value = page.has_more
      connect(Math.max(page.latest_seq, maxSeq()), gen)
    } catch (e) {
      if (gen !== generation) return
      error.value = e instanceof ApiError ? e.message : String(e)
    } finally {
      if (gen === generation) loading.value = false
    }
  }

  async function loadOlder(): Promise<number> {
    if (!hasMore.value || loadingOlder.value || items.value.length === 0) return 0
    const gen = generation
    loadingOlder.value = true
    try {
      const page = await api.timeline(id.value, { before: items.value[0].seq, limit: PAGE })
      if (gen !== generation) return 0
      add(page.items)
      hasMore.value = page.has_more
      error.value = null
      return page.items.length
    } catch (e) {
      if (gen === generation) error.value = e instanceof Error ? e.message : String(e)
      return 0
    } finally {
      if (gen === generation) loadingOlder.value = false
    }
  }

  watch(id, () => void load(), { immediate: true })
  onBeforeUnmount(() => {
    generation++
    close()
  })

  return { items, hasMore, loading, loadingOlder, error, connected, loadOlder, reload: load, add }
}
