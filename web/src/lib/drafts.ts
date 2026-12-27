// 每个实例没发出的草稿，切换页签或实例后还在。只放在内存里，刷新页面或退出登录后清空。

import { reactive } from 'vue'

export interface Draft {
  text: string
  /** 这份正文第一次发送时生成的 client_msg_id，改动正文后作废。 */
  key: string | null
}

const drafts = reactive(new Map<string, Draft>())

export function draftOf(instanceId: string): Draft {
  if (!drafts.has(instanceId)) drafts.set(instanceId, { text: '', key: null })
  return drafts.get(instanceId)!
}

export function clearDrafts() {
  drafts.clear()
}
