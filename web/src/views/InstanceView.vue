<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, provide, ref, toRef, watch } from 'vue'
import { onBeforeRouteLeave, onBeforeRouteUpdate, useRouter } from 'vue-router'
import { api } from '@/api'
import { ApiError, errorText } from '@/api/client'
import type { InstanceDetail, InstanceSummary, Meta } from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import StateBadge from '@/components/StateBadge.vue'
import { INSTANCE_CTX } from '@/lib/instanceContext'
import { OPERATION_LABELS, isRunning } from '@/lib/states'
import { failureText, useOperation } from '@/lib/useOperation'
import { useInstances } from '@/stores/instances'

const props = defineProps<{ id: string }>()
const id = toRef(props, 'id')
const store = useInstances()
const router = useRouter()

const detail = ref<InstanceDetail | null>(null)
const meta = ref<Meta | null>(null)
const loadError = ref<string | null>(null)
const notFound = ref(false)
const dirty = ref(false)
const menu = ref(false)
const confirm = ref<null | 'reset' | 'archive'>(null)
const more = ref<HTMLButtonElement | null>(null)
/** 菜单收起后菜单项不在了：先把焦点放回“更多”，对话框关闭时回到那里。 */
function ask(what: 'reset' | 'archive') {
  more.value?.focus()
  menu.value = false
  confirm.value = what
}
const confirmName = ref('')
const timedOut = ref(false)

async function reload() {
  try {
    detail.value = await api.instance(id.value)
    loadError.value = null
    notFound.value = false
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) notFound.value = true
    loadError.value = errorText(e)
  }
}

function applySummary(s: InstanceSummary) {
  if (detail.value && s.id === detail.value.id) {
    const prevOp = detail.value.operation
    detail.value = { ...detail.value, ...s }
    if (prevOp && !s.operation) void reload()
  }
  store.patch(s)
}

provide(INSTANCE_CTX, {
  id,
  detail,
  meta,
  reload,
  applySummary,
  setDirty: (d) => (dirty.value = d),
})

onMounted(async () => {
  meta.value = await store.loadMeta().catch(() => null)
})
watch(id, () => {
  detail.value = null
  timedOut.value = false
  void reload()
}, { immediate: true })

function guard(): boolean {
  return !dirty.value || window.confirm('有未保存的修改，确定离开吗？')
}
onBeforeRouteLeave(() => {
  if (!guard()) return false
  dirty.value = false
  return true
})
onBeforeRouteUpdate(() => {
  if (!guard()) return false
  dirty.value = false
  return true
})
function beforeUnload(e: BeforeUnloadEvent) {
  if (dirty.value) e.preventDefault()
}
onMounted(() => window.addEventListener('beforeunload', beforeUnload))
onBeforeUnmount(() => window.removeEventListener('beforeunload', beforeUnload))

const op = useOperation(async (done) => {
  timedOut.value = done.phase === 'failed' && done.error === 'stop_timed_out'
  await reload()
  await store.refresh()
  if (done.kind === 'archive' && done.phase === 'succeeded' && router.currentRoute.value.params.id === done.instance_id) {
    await router.push('/')
  }
})

const running = computed(() => (detail.value ? isRunning(detail.value.state) : false))
const inFlight = computed(() => op.running.value || !!detail.value?.operation)
const primary = computed(() => {
  const d = detail.value
  if (!d) return null
  if (d.enabled && d.state !== 'stopped') return 'stop'
  return 'start'
})

async function run(kind: string, extra: { force?: boolean; confirm?: boolean; confirm_name?: string } = {}) {
  menu.value = false
  if (!detail.value) return
  if (kind !== 'stop') timedOut.value = false
  await op.run(detail.value.id, kind, extra)
}

async function confirmReset() {
  confirm.value = null
  await run('reset', { confirm: true })
}
async function confirmArchive() {
  const name = confirmName.value
  confirm.value = null
  confirmName.value = ''
  await run('archive', { confirm_name: name })
}

const opText = computed(() => {
  const o = op.current.value ?? detail.value?.operation
  if (!o) return null
  const label = OPERATION_LABELS[o.kind] ?? o.kind
  if (o.phase === 'succeeded') return null
  if (o.phase === 'failed') return failureText(o)
  return `${label}：${o.phase}`
})
</script>

<template>
  <div class="instance">
    <div v-if="notFound" class="page">
      <p>找不到这个实例，可能已被归档。</p>
      <RouterLink to="/archived">查看已归档实例</RouterLink>
    </div>
    <template v-else-if="detail">
      <header class="head">
        <div class="title">
          <h1>{{ detail.name }}</h1>
          <StateBadge :state="detail.state" />
          <span class="muted">第 {{ detail.epoch }} 代</span>
          <span v-if="detail.can_manage" class="tag blue">管理 Agent</span>
          <span v-if="detail.backend === 'codex'" class="tag">Codex</span>
        </div>
        <div class="actions">
          <span v-if="opText" class="muted op" role="status">{{ opText }}</span>
          <button
            v-if="timedOut"
            type="button"
            class="btn danger"
            :disabled="op.running.value"
            @click="run('stop', { force: true })"
          >
            强制停止
          </button>
          <button
            v-if="primary === 'stop'"
            type="button"
            class="btn"
            :disabled="inFlight"
            @click="run('stop')"
          >
            停止
          </button>
          <button
            v-else
            type="button"
            class="btn primary"
            :disabled="inFlight"
            @click="run('start')"
          >
            启动
          </button>
          <div class="menu-wrap" @keydown.esc="menu = false">
            <button
              ref="more"
              type="button"
              class="btn"
              aria-haspopup="menu"
              :aria-expanded="menu"
              @click="menu = !menu"
            >
              更多 ▾
            </button>
            <div v-if="menu" class="menu" role="menu">
              <button role="menuitem" type="button" :disabled="inFlight" @click="run('restart')">
                重启
              </button>
              <button
                role="menuitem"
                type="button"
                :disabled="inFlight || !running"
                @click="run('stop', { force: true })"
              >
                强制停止
              </button>
              <button
                role="menuitem"
                type="button"
                class="danger"
                :disabled="inFlight"
                @click="ask('reset')"
              >
                重建系统…
              </button>
              <button
                role="menuitem"
                type="button"
                class="danger"
                :disabled="inFlight"
                @click="ask('archive')"
              >
                归档…
              </button>
            </div>
          </div>
        </div>
      </header>
      <p v-if="op.error.value" class="banner error op-error" role="alert">{{ op.error.value }}</p>
      <nav class="tabs" aria-label="实例页面">
        <RouterLink :to="{ name: 'conversation', params: { id } }" exact-active-class="active">
          会话
        </RouterLink>
        <RouterLink :to="{ name: 'overview', params: { id } }" active-class="active">概览</RouterLink>
        <RouterLink :to="{ name: 'jobs', params: { id } }" active-class="active">
          作业<span v-if="detail.jobs_running" class="count">{{ detail.jobs_running }}</span>
        </RouterLink>
        <RouterLink :to="{ name: 'memory', params: { id } }" active-class="active">记忆</RouterLink>
        <RouterLink :to="{ name: 'settings', params: { id } }" active-class="active">
          设置<span v-if="detail.pending_runtime" class="count" title="有待应用的运行设置">!</span>
        </RouterLink>
      </nav>
      <div class="tab-body">
        <RouterView :key="id" />
      </div>
    </template>
    <div v-else class="page">
      <p v-if="loadError" class="banner error">{{ loadError }}</p>
      <p v-else class="muted">正在读取…</p>
    </div>

    <AppModal :open="confirm === 'reset'" title="重建系统" @close="confirm = null">
      <p>重建会用基础系统重新创建这台电脑，以下内容会丢失：</p>
      <ul>
        <li>正在运行的进程和后台作业</li>
        <li><code>/root</code> 下的文件</li>
        <li>安装在 <code>/workspace</code> 以外的软件和配置</li>
      </ul>
      <p><code>/workspace</code>、对话记录和记忆会保留。待应用的运行设置在重建时生效。</p>
      <template #footer>
        <button type="button" class="btn" @click="confirm = null">取消</button>
        <button type="button" class="btn danger solid" @click="confirmReset">重建系统</button>
      </template>
    </AppModal>

    <AppModal :open="confirm === 'archive'" title="归档实例" @close="confirm = null">
      <p>
        归档会停止实例并释放它的消息入口，工作区和会话记录保留，之后可以在“已归档”中恢复。
      </p>
      <div class="field">
        <label for="archive-name">输入实例显示名 <strong>{{ detail?.name }}</strong> 以确认</label>
        <input id="archive-name" v-model="confirmName" type="text" autocomplete="off" />
      </div>
      <template #footer>
        <button type="button" class="btn" @click="confirm = null">取消</button>
        <button
          type="button"
          class="btn danger solid"
          :disabled="confirmName !== detail?.name"
          @click="confirmArchive"
        >
          归档
        </button>
      </template>
    </AppModal>
  </div>
</template>

<style scoped>
.instance {
  display: flex;
  flex-direction: column;
  min-height: 0;
  height: 100%;
}
.head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  padding: 12px 24px 8px;
}
.title {
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
}
.actions {
  display: flex;
  align-items: center;
  gap: 8px;
}
.op {
  font-size: 13px;
}
.menu-wrap {
  position: relative;
}
.menu {
  position: absolute;
  right: 0;
  top: 36px;
  z-index: 30;
  display: flex;
  flex-direction: column;
  min-width: 140px;
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  box-shadow: var(--shadow);
  padding: 4px;
}
.menu button {
  text-align: left;
  background: none;
  border: none;
  font: inherit;
  color: var(--text);
  padding: 6px 10px;
  border-radius: 4px;
  cursor: pointer;
}
.menu button:hover:not(:disabled) {
  background: var(--bg-soft);
}
.menu button:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}
.menu button.danger {
  color: var(--danger);
}
.op-error {
  margin: 0 24px 8px;
}
.tabs {
  display: flex;
  gap: 4px;
  padding: 0 24px;
  border-bottom: 1px solid var(--border);
}
.tabs a {
  padding: 8px 12px;
  color: var(--text-soft);
  text-decoration: none;
  border-bottom: 2px solid transparent;
  margin-bottom: -1px;
}
.tabs a.active {
  color: var(--text);
  border-bottom-color: var(--accent);
  font-weight: 500;
}
.count {
  margin-left: 4px;
  font-size: 11px;
  background: var(--bg-sunken);
  border-radius: 8px;
  padding: 0 5px;
}
.tab-body {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
@media (max-width: 767px) {
  .tabs { padding-inline: 8px; overflow-x: auto; }
  .tabs a { flex: none; display: flex; align-items: center; white-space: nowrap; }
}
</style>
