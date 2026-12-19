<script setup lang="ts">
import { onBeforeUnmount, ref, watch } from 'vue'
import type { InstanceSummary } from '@/api/types'
import { Phone } from '@/lib/live'
import AppModal from './AppModal.vue'

const props = defineProps<{ entry: 'home' | 'instance'; target?: InstanceSummary }>()
const open = ref(false)
const phase = ref<'idle' | 'connecting' | 'ready'>('idle')
const muted = ref(false)
const error = ref('')
const captions = ref<{ role: string; text: string }[]>([])
let phone: Phone | undefined

function end() {
  phone?.stop()
  phone = undefined
  phase.value = 'idle'
  muted.value = false
  captions.value = []
}
function close() {
  end()
  open.value = false
  error.value = ''
}
watch(() => [props.target?.id, props.target?.can_manage].join(), close)
onBeforeUnmount(end)

async function dial() {
  if (!props.target) return
  error.value = ''
  phase.value = 'connecting'
  let call: Phone | undefined
  try {
    call = new Phone((type, text, role) => {
      if (type === 'error') {
        end()
        error.value = text ?? '通话中断，请重新拨打。'
      } else if (type === 'ready') phase.value = 'ready'
      else if (type === 'caption' && text && role) {
        const last = captions.value.at(-1)
        if (last?.role === role) last.text = (last.text + text).slice(-400)
        else captions.value = [...captions.value.slice(-3), { role, text }]
      }
    })
    phone = call
    await call.start(props.entry, props.target.id)
  } catch {
    if (phone !== call) return
    end()
    error.value = '无法使用麦克风，请检查浏览器权限和安全连接。'
  }
}
function toggle() {
  muted.value = !muted.value
  phone?.mute(muted.value)
}
</script>

<template>
  <button class="btn" type="button" @click="open = true">{{ entry === 'home' ? '呼叫总管' : '语音通话' }}</button>
  <AppModal :open="open" title="语音通话" @close="close">
    <template v-if="target">
      <strong>{{ target.name }}</strong> · {{ target.can_manage ? '总管，有管理权限' : '普通实例' }}
      <p class="muted">语音通过 Main 发送给 OpenAI。挂断后，已交办的任务会继续执行，结果保留在会话页。</p>
      <p v-if="phase !== 'idle'" role="status">{{ phase === 'connecting' ? '正在连接…' : muted ? '麦克风已静音' : '通话中' }}</p>
      <p v-for="(line, idx) in captions" :key="idx"><b>{{ line.role === 'user' ? '你' : 'GPT-Live' }}</b>　{{ line.text }}</p>
      <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    </template>
    <p v-else>尚未设置总管。可以打开实例会话页，直接呼叫该实例。</p>
    <template #footer>
      <button v-if="phase === 'idle' && target" type="button" class="btn primary" @click="dial">开始通话</button>
      <button v-if="phase === 'ready'" type="button" class="btn" :aria-pressed="muted" @click="toggle">{{ muted ? '解除静音' : '静音' }}</button>
      <button v-if="phase !== 'idle'" type="button" class="btn danger" @click="close">挂断</button>
    </template>
  </AppModal>
</template>
