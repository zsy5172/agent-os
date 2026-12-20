<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { errorText, request } from '@/api/client'
import { pwa } from '@/lib/pwa'

const isIos = computed(() => /iPhone|iPad|iPod/.test(navigator.userAgent)
  || (/Mac/.test(navigator.userAgent) && navigator.maxTouchPoints > 1))
const { canInstall, installed, registrationError, registration } = pwa
const deviceStorage = 'agent-os-push-device'
interface Device {
  id: string
  name: string
  events: string[]
  endpoint_host: string
  last_accepted_at?: string
  last_error?: string
}
interface PushInfo {
  enabled: boolean
  reason?: string
  public_key?: string
  devices?: Device[]
  events?: string[]
}
const info = ref<PushInfo>()
const own = ref(localStorage.getItem(deviceStorage))
const name = ref((navigator.userAgent.includes('Mobile') ? '手机' : '浏览器') + '设备')
const selected = ref(['reply', 'ask'])
const error = ref('')
const feedback = ref('')
const busy = ref(false)
const labels: Record<string, string> = {
  reply: '回复', ask: '提问', progress: '进度', live_reply: '挂断后回复',
  attention: '实例需要处理', peer_paused: '实例间往来暂停', codex_blocked: 'Codex 账号',
  node_offline: '节点离线', node_invite: '节点邀请', im_disconnected: '消息入口断开',
}
const supported = computed(() => typeof Notification !== 'undefined' && 'PushManager' in window)
const current = computed(() => info.value?.devices?.find((item) => item.id === own.value))

async function load() {
  const first = !info.value
  info.value = await request<PushInfo>('/api/push')
  if (first && info.value.events) selected.value = info.value.events.filter((x) => x !== 'progress')
}
onMounted(() => { void load().catch((e) => { error.value = errorText(e) }) })

function decoded(base64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(base64.replace(/-/g, '+').replace(/_/g, '/'))
  return Uint8Array.from(binary, (c) => c.charCodeAt(0))
}
async function act(run: () => Promise<void>) {
  if (busy.value) return
  busy.value = true
  error.value = ''
  feedback.value = ''
  try { await run() }
  catch (e) { error.value = errorText(e) }
  finally { busy.value = false }
}
function enable() {
  if (!registration.value || !info.value?.public_key || !supported.value) return
  const reg = registration.value
  const applicationServerKey = decoded(info.value.public_key)
  void act(async () => {
    // 请求权限从用户点击开始，不在加载或后台自动弹窗。
    if (await Notification.requestPermission() !== 'granted') {
      throw new Error('浏览器没有授予通知权限。')
    }
    const existing = await reg.pushManager.getSubscription()
    let sub = existing
    if (existing) {
      const old = new Uint8Array(existing.options.applicationServerKey ?? new ArrayBuffer(0))
      if (old.length !== applicationServerKey.length || old.some((v, i) => v !== applicationServerKey[i])) {
        await existing.unsubscribe()
        sub = null
      }
    }
    sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey })
    const result = await request<{ id: string }>('/api/push', {
      method: 'POST', body: { name: name.value, events: selected.value, subscription: sub.toJSON() },
    })
    if (own.value && own.value !== result.id) {
      await request('/api/push/devices/' + encodeURIComponent(own.value), { method: 'DELETE' })
    }
    own.value = result.id
    localStorage.setItem(deviceStorage, result.id)
    await load()
    feedback.value = '已开启。可发送测试通知确认此设备能否收到。'
  })
}
function save(device: Device) {
  void act(async () => {
    await request('/api/push/devices/' + encodeURIComponent(device.id), {
      method: 'PUT', body: { name: device.name, events: device.events },
    })
    await load()
    feedback.value = '已保存。'
  })
}
function remove(device: Device) {
  void act(async () => {
    await request('/api/push/devices/' + encodeURIComponent(device.id), { method: 'DELETE' })
    if (device.id === own.value) {
      own.value = null
      localStorage.removeItem(deviceStorage)
      await (await registration.value?.pushManager.getSubscription())?.unsubscribe()
    }
    await load()
  })
}
function testSend(device: Device) {
  void act(async () => {
    await request('/api/push/devices/' + encodeURIComponent(device.id) + '/test', { method: 'POST' })
    feedback.value = '测试通知已排队。是否收到以本机系统通知为准。'
  })
}
</script>

<template>
  <section class="notifications">
    <h1>安装与通知</h1>
    <div class="card">
      <h2>安装管理页</h2>
      <p v-if="registrationError" role="status">{{ registrationError }}</p>
      <p v-else-if="installed">已从独立窗口打开。</p>
      <button v-else-if="canInstall" type="button" class="btn primary" @click="pwa.install()">
        安装 Agent OS
      </button>
      <p v-else-if="isIos">在 Safari 中选择「分享 → 添加到主屏幕」，然后从主屏图标打开并重新登录。</p>
      <p v-else>在浏览器菜单选择「安装 Agent OS」；macOS Safari 可选择「文件 → 添加到程序坞」。</p>
      <p class="muted">离线只保留管理页外壳，不保存会话、配置或附件。</p>
    </div>
    <div class="card">
      <h2>设备通知</h2>
      <p v-if="!info && !error">正在读取设置…</p>
      <p v-else-if="info && !info.enabled">{{ info.reason }}</p>
      <p v-else-if="isIos && !installed">先添加到主屏幕，再从主屏图标打开。</p>
      <p v-else-if="!supported || registrationError">此浏览器或地址不支持通知。</p>
      <template v-else>
        <p v-if="current">本机已开启。通知不含消息正文。</p>
        <form v-else-if="info?.enabled" @submit.prevent="enable">
          <label for="notify-name">设备名称</label>
          <input id="notify-name" v-model="name" required maxlength="60" />
          <fieldset>
            <legend>本机接收</legend>
            <label v-for="event in info.events" :key="event">
              <input v-model="selected" type="checkbox" :value="event" /> {{ labels[event] }}
            </label>
          </fieldset>
          <button type="submit" class="btn primary" :disabled="busy || !registration">
            在这台设备开启通知
          </button>
        </form>
      </template>
      <p v-if="error" role="alert">{{ error }}</p>
      <p v-if="feedback" role="status">{{ feedback }}</p>
      <button v-if="info?.enabled" type="button" class="btn small" :disabled="busy" @click="act(load)">刷新送达状态</button>
      <ul class="device-list">
        <li v-for="device in info?.devices" :key="device.id">
          <label>设备名称 <input v-model="device.name" required maxlength="60" /></label>
          <p class="muted">{{ device.endpoint_host }}{{ device.id === own ? ' · 本机' : '' }}</p>
          <fieldset>
            <legend>接收类型</legend>
            <label v-for="event in info?.events" :key="event">
              <input v-model="device.events" type="checkbox" :value="event" /> {{ labels[event] }}
            </label>
          </fieldset>
          <p v-if="device.last_accepted_at" class="muted">推送服务最近接受：{{ device.last_accepted_at }}（不代表设备显示）</p>
          <p v-if="device.last_error" role="status">上次错误：{{ device.last_error }}</p>
          <div class="device-actions">
            <button type="button" class="btn" :disabled="busy" @click="save(device)">保存</button>
            <button type="button" class="btn" :disabled="busy" @click="testSend(device)">发送测试通知</button>
            <button type="button" class="btn" :disabled="busy" @click="remove(device)">移除</button>
          </div>
        </li>
      </ul>
    </div>
  </section>
</template>

<style scoped>
.notifications { overflow: auto; padding: 16px; }
.notifications .card { max-width: 54rem; margin-top: 12px; }
.device-list { list-style: none; padding: 0; }
.device-list li { margin-top: 12px; padding: 12px; border: 1px solid var(--border); border-radius: var(--radius); }
.device-actions { display: flex; flex-wrap: wrap; gap: 8px; }
fieldset { display: flex; flex-wrap: wrap; gap: 12px; margin: 12px 0; }
@media (max-width: 767px) { .notifications .btn { min-height: 44px; } }
</style>
