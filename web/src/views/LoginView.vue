<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { ApiError } from '@/api/client'
import { useSession } from '@/stores/session'

const session = useSession()
const router = useRouter()
const route = useRoute()

const username = ref('')
const password = ref('')
const error = ref<string | null>(null)
const busy = ref(false)
const wait = ref(0)
const loadError = ref<string | null>(null)
let timer: ReturnType<typeof setInterval> | null = null

const configured = computed(() => session.info?.configured !== false)

function next() {
  const n = route.query.next
  return typeof n === 'string' && n.startsWith('/') && !n.startsWith('//') ? n : '/'
}

async function retry() {
  loadError.value = null
  try {
    const s = await session.load()
    if (s.authenticated) await router.replace(next())
  } catch (e) {
    loadError.value = e instanceof Error ? e.message : String(e)
  }
}
onMounted(retry)

function startWait(secs: number) {
  wait.value = Math.max(1, Math.ceil(secs))
  if (timer) clearInterval(timer)
  timer = setInterval(() => {
    wait.value -= 1
    if (wait.value <= 0 && timer) {
      clearInterval(timer)
      timer = null
    }
  }, 1000)
}
onBeforeUnmount(() => timer && clearInterval(timer))

async function submit() {
  if (busy.value || wait.value > 0) return
  error.value = null
  busy.value = true
  try {
    await session.login(username.value, password.value)
    password.value = ''
    await router.replace(next())
  } catch (e) {
    if (e instanceof ApiError) {
      if (e.status === 429) {
        const secs = Number(e.body.retry_after ?? 0)
        error.value = e.message
        if (secs > 0) startWait(secs)
      } else error.value = e.message
    } else error.value = String(e)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <main class="login">
    <div class="card login-card">
      <h1>Agent OS</h1>
      <template v-if="!configured">
        <p>管理员尚未配置，暂时不能登录。实例照常运行。</p>
        <ol>
          <li>在服务器上运行 <code>agent-os admin hash-password</code>，按提示输入两次密码。</li>
          <li>
            把输出的哈希写入 <code>/etc/agent-os/agent-os.toml</code> 的 <code>[admin]</code> 一节：
            <code>username</code> 与 <code>password_hash</code>。
          </li>
          <li>执行 <code>systemctl reload agent-os</code>，然后刷新本页。</li>
        </ol>
        <p v-if="session.info?.problem" class="muted">原因：{{ session.info.problem }}</p>
      </template>
      <form v-else @submit.prevent="submit">
        <div class="field">
          <label for="login-user">用户名</label>
          <input id="login-user" v-model="username" type="text" autocomplete="username" required autofocus />
        </div>
        <div class="field">
          <label for="login-pass">密码</label>
          <input
            id="login-pass"
            v-model="password"
            type="password"
            autocomplete="current-password"
            required
          />
        </div>
        <p v-if="error" class="error" role="alert">{{ error }}</p>
        <p v-if="loadError" class="error" role="alert">连不上 Main：{{ loadError }}</p>
        <button v-if="loadError" type="button" class="btn submit" @click="retry">重试连接</button>
        <button class="btn primary submit" type="submit" :disabled="busy || wait > 0">
          {{ wait > 0 ? `请等待 ${wait} 秒` : busy ? '正在登录…' : '登录' }}
        </button>
      </form>
    </div>
  </main>
</template>

<style scoped>
.login {
  min-height: 100%;
  display: grid;
  place-items: center;
  background: var(--bg-soft);
  padding: 16px;
}
.login-card {
  width: min(360px, 100%);
}
.login-card h1 {
  margin-bottom: 16px;
}
.submit {
  width: 100%;
  justify-content: center;
}
.error {
  color: var(--danger);
  margin: 0 0 12px;
}
ol {
  padding-left: 20px;
}
</style>
