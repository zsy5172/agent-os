<script setup lang="ts">
// 以 console 身份发消息（16）。Ctrl+Enter 或 ⌘+Enter 发送，Enter 换行。
// client_msg_id 在第一次发送时生成，失败后重试沿用同一个值，服务端只入库一次。
// 草稿按实例存放，离开页面再回来还在；在途的发送也按它核对，回来后不会重复发送。
import { computed, ref } from 'vue'
import { api, newKey } from '@/api'
import { errorText } from '@/api/client'
import type { SendResult } from '@/api/types'
import { draftOf } from '@/lib/drafts'
import { utf8Length } from '@/lib/format'

const props = withDefaults(
  defineProps<{ instanceId: string; name: string; hint: string; status: string; maxBytes?: number }>(),
  { maxBytes: 65536 },
)
const emit = defineEmits<{ sent: [SendResult] }>()

const draft = draftOf(props.instanceId)
const busy = ref(false)
const error = ref<string | null>(null)

const size = computed(() => utf8Length(draft.text))
const tooBig = computed(() => size.value > props.maxBytes)
const canSend = computed(() => draft.text.trim().length > 0 && !tooBig.value && !busy.value)

async function send() {
  if (!canSend.value) return
  const body = draft.text
  const key = (draft.key ??= newKey())
  busy.value = true
  error.value = null
  try {
    const r = await api.send(props.instanceId, key, body)
    // duplicate=true 表示这条消息此前已入库，同样视为已发送。
    // 网络往返期间可能已经在写下一条，只有原来的草稿可以清空。
    if (draft.key === key) {
      draft.text = ''
      draft.key = null
    }
    emit('sent', r)
  } catch (e) {
    error.value =
      draft.key === key
        ? `${errorText(e)}。可以重试，不会重复发送。`
        : `上一条消息未确认送达：${errorText(e)}。当前输入将作为新消息发送。`
  } finally {
    busy.value = false
  }
}

function onInput() {
  // 正文改动后视为新消息，换一个 client_msg_id；未改动的重试沿用原值。
  draft.key = null
  error.value = null
}

function onKey(e: KeyboardEvent) {
  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
    e.preventDefault()
    void send()
  }
}
</script>

<template>
  <form class="composer" @submit.prevent="send">
    <div class="status" role="status">
      <span>{{ status }}</span>
      <span class="muted">· {{ hint }}</span>
    </div>
    <label class="visually-hidden" for="composer-text">给 {{ name }} 发消息</label>
    <textarea
      id="composer-text"
      v-model="draft.text"
      rows="3"
      :placeholder="`给 ${name} 发消息…（Ctrl+Enter 发送）`"
      :aria-invalid="tooBig"
      @input="onInput"
      @keydown="onKey"
    />
    <div class="row foot">
      <span v-if="tooBig" class="error">超过 {{ Math.floor(maxBytes / 1024) }} KB 上限</span>
      <span v-if="error" class="error" role="alert">{{ error }}</span>
      <span class="spacer" />
      <button type="submit" class="btn primary" :disabled="!canSend">
        {{ busy ? '正在发送…' : error && draft.key ? '重试' : '发送' }}
      </button>
    </div>
  </form>
</template>

<style scoped>
.composer {
  border-top: 1px solid var(--border);
  padding: 8px 24px 12px;
  background: var(--bg-soft);
}
.status {
  font-size: 12px;
  margin-bottom: 4px;
}
textarea {
  width: 100%;
  min-height: 64px;
  max-height: 40vh;
}
.foot {
  margin-top: 6px;
}
.error {
  color: var(--danger);
  font-size: 12px;
}
@media (max-width: 767px) {
  .composer { padding: 6px 10px 8px; }
  textarea { font-size: 16px; }
}
</style>
