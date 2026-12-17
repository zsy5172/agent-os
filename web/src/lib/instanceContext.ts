// 实例页向各标签页提供的上下文。

import { inject, type InjectionKey, type Ref } from 'vue'
import type { InstanceDetail, InstanceSummary, Meta } from '@/api/types'

export interface InstanceContext {
  id: Ref<string>
  detail: Ref<InstanceDetail | null>
  meta: Ref<Meta | null>
  reload: () => Promise<void>
  /** 会话推送的 state 事件。 */
  applySummary: (s: InstanceSummary) => void
  /** 标签页登记“有未保存的修改”，切换前确认。 */
  setDirty: (dirty: boolean) => void
}

export const INSTANCE_CTX: InjectionKey<InstanceContext> = Symbol('instance')

export function useInstanceContext(): InstanceContext {
  const ctx = inject(INSTANCE_CTX)
  if (!ctx) throw new Error('INSTANCE_CTX 未提供')
  return ctx
}
