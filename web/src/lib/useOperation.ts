// 生命周期操作：每次点击一个幂等键，202 后每秒读取进度直到结束（16、A39）。

import { ref } from 'vue'
import { api, newKey } from '@/api'
import { ApiError } from '@/api/client'
import { operationDone, type Operation } from '@/api/types'

const POLL_MS = 1000

export function useOperation(onFinished?: (op: Operation) => void) {
  const current = ref<Operation | null>(null)
  const error = ref<string | null>(null)
  const running = ref(false)

  async function track(op: Operation): Promise<Operation> {
    current.value = op
    while (!operationDone(op)) {
      await new Promise((r) => setTimeout(r, POLL_MS))
      op = await api.operation(op.id)
      current.value = op
    }
    return op
  }

  async function run(
    id: string,
    kind: string,
    extra: { force?: boolean; confirm?: boolean; confirm_name?: string } = {},
  ): Promise<Operation | null> {
    const key = newKey()
    error.value = null
    running.value = true
    try {
      let op: Operation
      try {
        op = await api.operate(id, kind, key, extra)
      } catch (e) {
        // 网络错误时用同一个键重试一次，服务端按幂等键去重。
        if (e instanceof ApiError && e.status === 0) op = await api.operate(id, kind, key, extra)
        else if (e instanceof ApiError && e.status === 409 && e.body.operation) {
          op = e.body.operation as Operation
          error.value = '已有操作在进行，正在跟踪该操作'
        } else throw e
      }
      const done = await track(op)
      if (done.phase === 'failed') error.value = failureText(done)
      onFinished?.(done)
      return done
    } catch (e) {
      error.value = e instanceof Error ? e.message : String(e)
      return null
    } finally {
      running.value = false
    }
  }

  return { current, error, running, run, track }
}

export function failureText(op: Operation): string {
  if (op.error === 'stop_timed_out') return '停止超时，可以强制停止，也可以等它自己退出'
  return op.error ? `操作失败：${op.error}` : '操作失败'
}
