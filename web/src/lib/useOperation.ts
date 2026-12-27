// 生命周期操作：每次点击一个幂等键，202 后每秒读取进度直到结束（16、A39）。

import { onScopeDispose, ref } from 'vue'
import { api, newKey } from '@/api'
import { ApiError } from '@/api/client'
import { operationDone, type Operation } from '@/api/types'

const POLL_MS = 1000

export function useOperation(onFinished?: (op: Operation) => void) {
  const current = ref<Operation | null>(null)
  const error = ref<string | null>(null)
  const running = ref(false)
  let disposed = false
  onScopeDispose(() => { disposed = true })

  async function track(op: Operation): Promise<Operation> {
    current.value = op
    while (!disposed && !operationDone(op)) {
      await new Promise((r) => setTimeout(r, POLL_MS))
      if (disposed) break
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
        op = await api.operate(id, kind, key, extra).catch((e: unknown) => {
          // 网络错误时用同一个键重试一次，两次响应都可能返回在途操作。
          if (e instanceof ApiError && e.status === 0) return api.operate(id, kind, key, extra)
          throw e
        })
      } catch (e) {
        if (e instanceof ApiError && e.status === 409 && e.body.operation) {
          op = e.body.operation as Operation
          error.value = '已有操作在进行，正在跟踪该操作'
        } else throw e
      }
      const done = await track(op)
      if (disposed) return null
      error.value = done.phase === 'failed' ? failureText(done) : null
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
