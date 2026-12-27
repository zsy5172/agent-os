<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import { imApi, type ImChat, type ImEntry, type ImRejected } from '@/api/im'
import type { InstanceSummary } from '@/api/types'

const MAX_BYTES = 100 * 1024 * 1024
const platform: Record<string, string> = { feishu: '飞书', 'wecom-bot': '企业微信智能机器人' }
const state: Record<string, string> = {
  connected: '已连接', connecting: '正在连接', stopped: '已停止', needs_secret: '需填写密钥',
  replaced: '连接被替换', error: '连接异常', bound: '已绑定', unbound: '未绑定', unavailable: '不可用',
}
const entries = ref<ImEntry[]>([])
const chats = ref<ImChat[]>([])
const instances = ref<InstanceSummary[]>([])
const selected = ref('')
const busy = ref(false)
const loaded = ref(false)
const error = ref('')
const current = computed(() => entries.value.find(entry => entry.name === selected.value))
const discovered = computed(() => chats.value.filter(chat => chat.entry === selected.value))

type EntryForm = {
  existing: boolean
  name: string
  adapter: string
  public_id: string
  secret: string
  max_attachment_bytes: number
  enabled: boolean
}
const entryForm = ref<EntryForm | null>(null)
const binding = ref<{ chat: ImChat; instance: string; label: string } | null>(null)
const operators = ref<{ chat: ImChat; value: string; rejected: ImRejected[] } | null>(null)
const names = ref<{ entry: string; value: string } | null>(null)
function time(value: string) {
  return new Date(value).toLocaleString()
}
function choose(name: string) {
  selected.value = name
  entryForm.value = null
  binding.value = null
  operators.value = null
  names.value = null
}
async function reload() {
  const [e, c, i] = await Promise.all([imApi.entries(), imApi.chats(), api.instances()])
  entries.value = e.items
  chats.value = c.items
  instances.value = i.items.filter(item => !item.archived)
  if (!entries.value.some(entry => entry.name === selected.value)) choose(entries.value[0]?.name ?? '')
  loaded.value = true
}
async function run(fn: () => Promise<void>) {
  if (busy.value) return
  error.value = ''
  busy.value = true
  try { await fn() }
  catch (e) { error.value = errorText(e) }
  finally { busy.value = false }
}
onMounted(() => void run(reload))
function editEntry(entry?: ImEntry) {
  binding.value = null
  operators.value = null
  names.value = null
  entryForm.value = {
    existing: !!entry, name: entry?.name ?? '', adapter: entry?.adapter ?? 'feishu',
    public_id: entry?.public_id ?? '', secret: '',
    max_attachment_bytes: entry?.max_attachment_bytes ?? MAX_BYTES, enabled: entry?.enabled ?? false,
  }
}
async function saveEntry() {
  const form = entryForm.value
  if (!form) return
  await run(async () => {
    const settings = {
      public_id: form.public_id.trim(),
      max_attachment_bytes: form.max_attachment_bytes,
      enabled: form.enabled,
    }
    try {
      if (form.existing) {
        await imApi.update(form.name, { ...settings, ...(form.secret ? { secret: form.secret } : {}) })
      } else {
        await imApi.create({ ...settings, name: form.name, adapter: form.adapter, secret: form.secret })
      }
    } finally {
      // The write-only value must never persist in frontend state after the attempt.
      form.secret = ''
    }
    choose(form.name)
    await reload()
  })
}
async function removeEntry(entry: ImEntry) {
  if (!window.confirm('确定删除入口「' + entry.name + '」？已绑定的会话需要先解除绑定。')) return
  await run(async () => { await imApi.remove(entry.name); await reload() })
}
function allowedTargets(chat: ImChat) {
  return instances.value.filter(item => chat.kind === 'p2p' || !item.can_manage)
}
function targetOf(chat: ImChat) {
  return instances.value.find(item => item.id === chat.instance_id)
}
function editBinding(chat: ImChat) {
  operators.value = null
  names.value = null
  binding.value = { chat, instance: chat.instance_id ?? '', label: chat.label ?? '' }
}
async function saveBinding() {
  const draft = binding.value
  if (!draft?.instance) return
  await run(async () => {
    await imApi.bind(draft.chat, draft.instance, draft.label.trim() || null)
    binding.value = null
    await reload()
  })
}
async function unbind(chat: ImChat) {
  if (!window.confirm('解除绑定后，不再把新消息投到原实例。已经受理的消息不迁移。确定解除？')) return
  await run(async () => {
    await imApi.unbind(chat)
    binding.value = null
    operators.value = null
    await reload()
  })
}
const users = (value: string) => [...new Set(value.split(/\s+/).filter(Boolean))]
async function editOperators(chat: ImChat) {
  await run(async () => {
    const [listed, rejected] = await Promise.all([imApi.operators(chat), imApi.rejections(chat.entry)])
    binding.value = null
    names.value = null
    operators.value = {
      chat,
      value: listed.items.map(item => item.user_id).join('\n'),
      rejected: rejected.items.filter(item => item.route === chat.entry + ':' + chat.chat_key),
    }
  })
}
function addOperator(user: string) {
  if (operators.value) operators.value.value = users(operators.value.value + '\n' + user).join('\n')
}
async function saveOperators() {
  const draft = operators.value
  if (!draft) return
  await run(async () => {
    await imApi.saveOperators(draft.chat, users(draft.value))
    operators.value = null
    await reload()
  })
}
async function editNames(entry: string) {
  await run(async () => {
    const listed = await imApi.names(entry)
    binding.value = null
    operators.value = null
    names.value = { entry, value: listed.items.map(item => item.user_id + '\t' + item.name).join('\n') }
  })
}
async function saveNames() {
  const draft = names.value
  if (!draft) return
  await run(async () => {
    const pairs = draft.value.split(/\r?\n/).map(line => line.trim()).filter(Boolean).map(line => {
      const m = /^(\S+)\s+(.+)$/.exec(line)
      if (!m || !m[1] || !m[2]) throw new Error('每行需填写一个用户 ID、空格和显示称呼。')
      return [m[1], m[2]] as const
    })
    await imApi.saveNames(draft.entry, Object.fromEntries(pairs))
    names.value = null
  })
}
</script>

<template>
  <section class="im-page">
    <header class="im-head">
      <div>
        <h1>消息入口</h1>
        <p class="muted">由 Main 主动连接飞书和企业微信。机器人收到消息后，会话才会出现在这里。</p>
      </div>
      <div class="im-actions">
        <button type="button" class="btn" :disabled="busy" @click="run(reload)">刷新状态</button>
        <button type="button" class="btn primary" :disabled="busy" @click="editEntry()">新建入口</button>
      </div>
    </header>
    <p v-if="error" class="error" role="alert">{{ error }}</p>
    <p v-if="busy && !loaded" role="status">正在读取入口和会话。</p>
    <p v-if="loaded && entries.length === 0" class="muted">还没有消息入口。</p>
    <ul v-if="entries.length" class="im-entry-list" aria-label="入口列表">
      <li v-for="entry in entries" :key="entry.name">
        <button type="button" class="btn" :disabled="busy" :aria-pressed="selected === entry.name" @click="choose(entry.name)">
          {{ entry.name }} · {{ platform[entry.adapter] ?? entry.adapter }} · {{ state[entry.state] ?? entry.state }}
        </button>
      </li>
    </ul>

    <form v-if="entryForm" class="im-panel" aria-label="入口配置" @submit.prevent="saveEntry">
      <h2>{{ entryForm.existing ? '修改入口' : '新建消息入口' }}</h2>
      <fieldset :disabled="busy">
        <div class="im-fields">
          <label>入口名
            <input v-model="entryForm.name" :readonly="entryForm.existing" required pattern="[a-z][a-z0-9\-]{0,31}" maxlength="32" autocomplete="off">
          </label>
          <label>平台
            <select v-model="entryForm.adapter" :disabled="entryForm.existing">
              <option value="feishu">飞书</option>
              <option value="wecom-bot">企业微信智能机器人</option>
            </select>
          </label>
          <label>{{ entryForm.adapter === 'feishu' ? 'App ID' : 'Bot ID' }}
            <input v-model="entryForm.public_id" required maxlength="200" autocomplete="off" spellcheck="false">
          </label>
          <label>密钥
            <input v-model="entryForm.secret" type="password" :required="!entryForm.existing" maxlength="1024" autocomplete="new-password" spellcheck="false">
            <small class="muted">{{ entryForm.existing ? '留空保留当前密钥，不会回显。' : '仅在保存时写入，不会回显。' }}</small>
          </label>
          <label>附件上限（字节）
            <input v-model.number="entryForm.max_attachment_bytes" type="number" min="1" :max="MAX_BYTES" step="1" required>
          </label>
          <label class="im-toggle"><input v-model="entryForm.enabled" type="checkbox">启用入口</label>
          <small class="muted">同一个机器人只能在一个 Main 上启用一个入口。</small>
        </div>
        <div class="im-actions">
          <button type="submit" class="btn primary">保存入口</button>
          <button type="button" class="btn" @click="entryForm = null">取消</button>
        </div>
      </fieldset>
    </form>

    <section v-if="current" class="im-panel" :aria-label="'入口 ' + current.name">
      <header class="im-head">
        <div>
          <h2>{{ current.name }}</h2>
          <p>{{ platform[current.adapter] ?? current.adapter }} · {{ current.public_id }} · {{ current.secret_set ? '密钥已设置' : '密钥未设置' }}</p>
          <p class="muted" role="status">
            {{ state[current.state] ?? current.state }}
            <template v-if="current.state_since"> · {{ time(current.state_since) }}</template>
          </p>
          <p v-if="current.last_error" class="error">{{ current.last_error }}</p>
          <p v-if="current.last_outage" class="muted">最近断线：{{ time(current.last_outage[0]) }} 至 {{ time(current.last_outage[1]) }}</p>
        </div>
        <div class="im-actions">
          <button type="button" class="btn" :disabled="busy" @click="editEntry(current)">修改入口</button>
          <button type="button" class="btn" :disabled="busy" @click="editNames(current.name)">发送人称呼</button>
          <button type="button" class="btn danger" :disabled="busy" @click="removeEntry(current)">删除入口</button>
        </div>
      </header>
      <h3>已发现的会话</h3>
      <p v-if="!discovered.length" class="muted">还没有会话。给机器人发私聊，或在群里 @ 它，再刷新状态。</p>
      <ul v-else class="im-chats">
        <li v-for="chat in discovered" :key="chat.chat_key">
          <div>
            <strong>{{ chat.label || chat.chat_key }}</strong>
            <p class="muted">{{ chat.kind === 'p2p' ? '私聊' : '群聊' }} · {{ state[chat.state] ?? chat.state }} · {{ targetOf(chat)?.name ?? chat.instance_id ?? '没有目标实例' }}</p>
          </div>
          <div class="im-actions">
            <button type="button" class="btn" :disabled="busy" @click="editBinding(chat)">{{ chat.instance_id ? '修改绑定' : '绑定' }}</button>
            <button v-if="chat.instance_id" type="button" class="btn" :disabled="busy" @click="unbind(chat)">解除绑定</button>
            <button v-if="chat.kind === 'p2p' && targetOf(chat)?.can_manage" type="button" class="btn" :disabled="busy" @click="editOperators(chat)">指定管理人员</button>
          </div>
        </li>
      </ul>

      <form v-if="binding" aria-label="会话绑定" @submit.prevent="saveBinding">
        <h3>绑定：{{ binding.chat.label || binding.chat.chat_key }}</h3>
        <fieldset :disabled="busy">
          <p>实例的回复会发到这个外部会话，所有会话成员都能看到。收到的附件会存入实例工作区。</p>
          <label>目标实例
            <select v-model="binding.instance" :disabled="!!binding.chat.instance_id" required>
              <option value="">请选择</option>
              <option v-for="item in allowedTargets(binding.chat)" :key="item.id" :value="item.id">
                {{ item.name }}{{ item.can_manage ? '（管理实例）' : '' }}
              </option>
            </select>
          </label>
          <small class="muted">{{ binding.chat.instance_id ? '换实例前，请先解除原绑定，再重新选择。' : '管理实例只允许私聊，并且只接受指定人员的消息。' }}</small>
          <label>会话称呼 <input v-model="binding.label" maxlength="60" autocomplete="off"></label>
          <div class="im-actions">
            <button type="submit" class="btn primary">保存绑定</button>
            <button type="button" class="btn" @click="binding = null">取消</button>
          </div>
        </fieldset>
      </form>

      <form v-if="operators" aria-label="管理人员" @submit.prevent="saveOperators">
        <h3>指定管理人员</h3>
        <fieldset :disabled="busy">
          <p>这些平台用户可以通过该私聊给管理实例发指令。留空表示不授权任何人。</p>
          <label>平台用户 ID（每行一个） <textarea v-model="operators.value" rows="4" spellcheck="false" autocomplete="off" /></label>
          <div v-if="operators.rejected.length">
            <p class="muted">该会话最近被拒绝的发送人：</p>
            <ul>
              <li v-for="item in operators.rejected" :key="item.user_id">
                {{ item.user_id }} · {{ time(item.last_at) }}
                <button type="button" class="btn" @click="addOperator(item.user_id)">加入名单</button>
              </li>
            </ul>
          </div>
          <div class="im-actions">
            <button type="submit" class="btn primary">保存管理人员</button>
            <button type="button" class="btn" @click="operators = null">取消</button>
          </div>
        </fieldset>
      </form>

      <form v-if="names" aria-label="发送人称呼" @submit.prevent="saveNames">
        <h3>发送人称呼</h3>
        <fieldset :disabled="busy">
          <p class="muted">只改变显示，不授予管理权限。保存时替换本入口的整份称呼表。</p>
          <label>用户 ID 和称呼（每行一组，中间用空格隔开）
            <textarea v-model="names.value" rows="5" spellcheck="false" autocomplete="off" />
          </label>
          <div class="im-actions">
            <button type="submit" class="btn primary">保存称呼</button>
            <button type="button" class="btn" @click="names = null">取消</button>
          </div>
        </fieldset>
      </form>
    </section>
  </section>
</template>

<style scoped>
.im-page { max-width: 64rem; margin-inline: auto; display: grid; gap: 1rem; overflow-wrap: anywhere; }
.im-head, .im-chats li { display: flex; flex-wrap: wrap; justify-content: space-between; align-items: start; gap: .75rem; }
.im-head p, .im-chats p { margin: .35rem 0; }
.im-actions, .im-entry-list { display: flex; flex-wrap: wrap; align-items: center; gap: .5rem; }
.im-entry-list, .im-chats { list-style: none; padding: 0; margin: 0; }
.im-entry-list button[aria-pressed='true'] { outline: 2px solid var(--accent, #4267c5); outline-offset: 1px; }
.im-panel { border: 1px solid var(--border, #8886); border-radius: .5rem; padding: 1rem; min-width: 0; }
.im-chats li { border-top: 1px solid var(--border, #8886); padding: .65rem 0; }
.im-fields { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 13rem), 1fr)); gap: .75rem; }
fieldset { border: 0; margin: 0; padding: 0; min-width: 0; }
form > fieldset { display: grid; gap: .75rem; }
label { display: grid; gap: .25rem; min-width: 0; }
input:not([type='checkbox']), select, textarea { min-width: 0; width: 100%; box-sizing: border-box; }
.im-toggle { display: flex; align-items: center; }
@media (max-width: 767px) {
}
</style>
