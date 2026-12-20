<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api } from '@/api'
import { ApiError, errorText } from '@/api/client'
import type { CodexAccount, CodexLogin, Meta } from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import { dateTime } from '@/lib/format'
import { useInstances } from '@/stores/instances'

const store = useInstances()
const meta = ref<Meta | null>(null)
const accounts = ref<CodexAccount[]>([])
const error = ref<string | null>(null)
const busy = ref<string | null>(null)
const device = ref<{ account: string; url: string; code: string } | null>(null)
let timer: ReturnType<typeof setInterval> | null = null

async function load() {
  try {
    accounts.value = (await api.accounts()).items
  } catch (e) {
    error.value = errorText(e)
  }
}

onMounted(async () => {
  try {
    meta.value = await store.loadMeta()
  } catch (e) {
    error.value = errorText(e)
  }
  await load()
  timer = setInterval(() => void load(), 5000)
})
onBeforeUnmount(() => timer && clearInterval(timer))

// 新建
const showNew = ref(false)
const form = ref({ id: '', name: '', method: 'chatgpt', api_key_connection: '' })
const idError = computed(() => {
  const v = form.value.id
  if (!v) return null
  if (!/^[a-z0-9][a-z0-9-]{0,31}$/.test(v)) return '1 到 32 个小写字母、数字或连字符，不以连字符开头。'
  if (accounts.value.some((a) => a.id === v)) return '已有同名账号。'
  return null
})
const fieldError = ref<string | null>(null)

function openNew() {
  form.value = {
    id: '',
    name: '',
    method: 'chatgpt',
    api_key_connection: meta.value?.model_connections[0]?.name ?? '',
  }
  fieldError.value = null
  showNew.value = true
}

async function create() {
  const f = form.value
  if (!f.id || idError.value) return
  busy.value = 'new'
  fieldError.value = null
  try {
    await api.createAccount({
      id: f.id,
      name: f.name.trim() || undefined,
      method: f.method,
      api_key_connection: f.method === 'api_key' ? f.api_key_connection : undefined,
    })
    showNew.value = false
    await load()
  } catch (e) {
    fieldError.value = errorText(e)
  } finally {
    busy.value = null
  }
}

async function login(a: CodexAccount) {
  busy.value = a.id
  error.value = null
  try {
    const r: CodexLogin = await api.loginAccount(a.id, a.method)
    if (r.verification_url && r.user_code) {
      device.value = { account: a.id, url: r.verification_url, code: r.user_code }
    }
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

async function logout(a: CodexAccount) {
  busy.value = a.id
  error.value = null
  try {
    await api.logoutAccount(a.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

const removeTarget = ref<CodexAccount | null>(null)
async function remove() {
  const a = removeTarget.value
  removeTarget.value = null
  if (!a) return
  busy.value = a.id
  try {
    await api.deleteAccount(a.id)
    await load()
  } catch (e) {
    error.value = e instanceof ApiError && e.status === 409 ? `${errorText(e)}` : errorText(e)
  } finally {
    busy.value = null
  }
}

const STATUS: Record<string, string> = {
  logged_in: '已登录',
  logged_out: '未登录',
  pending: '等待登录',
  error: '出错',
}
function statusText(s: string): string {
  return STATUS[s] ?? s
}
function statusTone(s: string): string {
  return s === 'logged_in' ? 'green' : s === 'error' ? 'red' : s === 'pending' ? 'yellow' : ''
}
const PROCESS: Record<string, string> = { running: '运行中', starting: '启动中', unavailable: '不可用' }

function userNames(a: CodexAccount): string {
  return a.users
    .map((u) => {
      if (typeof u === 'string') return store.items.find((i) => i.id === u)?.name ?? u
      if (u && typeof u === 'object') {
        const o = u as Record<string, unknown>
        return String(o.name ?? o.id ?? '')
      }
      return ''
    })
    .filter(Boolean)
    .join('、')
}

function identityText(a: CodexAccount): string {
  const i = a.identity
  if (!i) return ''
  return String(i.email ?? i.account ?? i.plan ?? '')
}
</script>

<template>
  <div class="page accounts">
    <div class="row">
      <h1>Codex 账号</h1>
      <span class="spacer" />
      <button type="button" class="btn primary" :disabled="!meta?.codex.configured" @click="openNew">
        新建账号
      </button>
    </div>
    <p v-if="meta && !meta.codex.configured" class="banner">
      服务没有配置 Codex{{ meta.codex.problem ? `：${meta.codex.problem}` : '' }}。在配置文件的
      <code>[codex]</code> 一节填写后重启服务。
    </p>
    <p v-else-if="meta?.codex.version" class="muted">Codex {{ meta.codex.version }}</p>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>

    <p v-if="!accounts.length" class="muted">还没有账号。每个账号对应一个独立的 Codex 登录，可供多个实例共用。</p>
    <table data-mobile="cards" v-else class="data">
      <thead>
        <tr><th>账号</th><th>方式</th><th>状态</th><th>账号进程</th><th>使用的实例</th><th>操作</th></tr>
      </thead>
      <tbody>
        <tr v-for="a in accounts" :key="a.id">
          <td data-label="账号">
            <div>{{ a.name || a.id }}</div>
            <div class="muted mono small">{{ a.id }}</div>
          </td>
          <td data-label="方式">{{ a.method === 'chatgpt' ? 'ChatGPT 设备码' : `API 密钥（${a.api_key_connection}）` }}</td>
          <td data-label="状态">
            <span class="tag" :class="statusTone(a.status)">{{ statusText(a.status) }}</span>
            <div v-if="identityText(a)" class="small">{{ identityText(a) }}</div>
            <div v-if="a.diagnostic" class="small error">{{ a.diagnostic }}</div>
          </td>
          <td data-label="账号进程">{{ PROCESS[a.process] ?? a.process }}</td>
          <td data-label="使用的实例">{{ userNames(a) || '—' }}</td>
          <td data-label="操作" class="ops">
            <button
              v-if="a.status !== 'logged_in'"
              type="button"
              class="btn small"
              :disabled="busy === a.id"
              @click="login(a)"
            >
              登录
            </button>
            <button v-else type="button" class="btn small" :disabled="busy === a.id" @click="logout(a)">
              退出登录
            </button>
            <button
              type="button"
              class="btn small danger"
              :disabled="busy === a.id || a.users.length > 0"
              :title="a.users.length ? '仍有实例使用这个账号' : ''"
              @click="removeTarget = a"
            >
              删除
            </button>
          </td>
        </tr>
      </tbody>
    </table>
    <p class="muted small">更新于 {{ dateTime(new Date().toISOString()) }}，每 5 秒刷新。</p>

    <AppModal :open="showNew" title="新建 Codex 账号" @close="showNew = false">
      <form id="new-account" @submit.prevent="create">
        <div class="field">
          <label for="acc-id">账号 ID</label>
          <input id="acc-id" v-model.trim="form.id" type="text" autocomplete="off" :aria-invalid="!!idError" />
          <span :class="idError ? 'error' : 'hint'">{{ idError ?? '例如 team-plus，建好后不能修改。' }}</span>
        </div>
        <div class="field">
          <label for="acc-name">名称（可选）</label>
          <input id="acc-name" v-model="form.name" type="text" />
        </div>
        <div class="field">
          <span class="label">登录方式</span>
          <label><input v-model="form.method" type="radio" value="chatgpt" /> ChatGPT 账号（设备码）</label>
          <label><input v-model="form.method" type="radio" value="api_key" /> OpenAI 官方连接的 API 密钥</label>
        </div>
        <div v-if="form.method === 'api_key'" class="field">
          <label for="acc-conn">模型连接</label>
          <select id="acc-conn" v-model="form.api_key_connection">
            <option v-for="c in meta?.model_connections ?? []" :key="c.name" :value="c.name">{{ c.name }}</option>
          </select>
          <span class="hint">密钥保存在服务器的配置中，页面不显示也不接受密钥。</span>
        </div>
        <p v-if="fieldError" class="error">{{ fieldError }}</p>
      </form>
      <template #footer>
        <button type="button" class="btn" @click="showNew = false">取消</button>
        <button type="submit" form="new-account" class="btn primary" :disabled="!form.id || !!idError || busy === 'new'">
          创建
        </button>
      </template>
    </AppModal>

    <AppModal :open="!!device" title="用设备码登录" @close="device = null">
      <template v-if="device">
        <p>在任意设备的浏览器中打开下面的地址，输入设备码并登录 ChatGPT 账号。登录完成后本页状态会变为“已登录”。</p>
        <p>
          <a :href="device.url" target="_blank" rel="noopener noreferrer">{{ device.url }}</a>
        </p>
        <p class="code mono">{{ device.code }}</p>
      </template>
      <template #footer>
        <button type="button" class="btn" @click="device = null">关闭</button>
      </template>
    </AppModal>

    <AppModal :open="!!removeTarget" title="删除账号" @close="removeTarget = null">
      <p>确定删除账号 <code>{{ removeTarget?.id }}</code> 吗？它的登录信息会从服务器上删除。</p>
      <template #footer>
        <button type="button" class="btn" @click="removeTarget = null">取消</button>
        <button type="button" class="btn danger solid" @click="remove">删除</button>
      </template>
    </AppModal>
  </div>
</template>

<style scoped>
h1 {
  font-size: 20px;
}
.ops {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}
.small {
  font-size: 12px;
}
.error {
  color: var(--danger);
}
.hint {
  font-size: 12px;
  color: var(--text-faint);
}
.code {
  font-size: 24px;
  letter-spacing: 0.1em;
  text-align: center;
  padding: 8px;
  background: var(--bg-soft);
  border-radius: var(--radius);
}
.field label {
  font-weight: normal;
}
</style>
