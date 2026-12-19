<script setup lang="ts">
import LiveCall from '@/components/LiveCall.vue'
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { api } from '@/api'
import { errorText } from '@/api/client'
import StateBadge from '@/components/StateBadge.vue'
import { needsAttention } from '@/lib/states'
import { savedTheme, setTheme, type ThemeChoice } from '@/lib/theme'
import { useInstances } from '@/stores/instances'
import { useSession } from '@/stores/session'

const store = useInstances()
const session = useSession()
const router = useRouter()
const route = useRoute()

const drawer = ref(false)
const theme = ref<ThemeChoice>(savedTheme())
const pauseError = ref<string | null>(null)
const resuming = ref<number | null>(null)

const THEMES: { value: ThemeChoice; label: string }[] = [
  { value: 'system', label: '跟随系统' },
  { value: 'light', label: '浅色' },
  { value: 'dark', label: '深色' },
]

onMounted(() => store.start())
onBeforeUnmount(() => store.stop())
watch(theme, (t) => setTheme(t))
watch(
  () => route.fullPath,
  () => (drawer.value = false),
)

const currentId = computed(() => (typeof route.params.id === 'string' ? route.params.id : null))
const counts = computed(() => store.list?.counts)
const pauses = computed(() => store.list?.peer_pauses ?? [])

async function logout() {
  await session.logout()
  await router.push({ name: 'login' })
}

async function resume(p: { id: number; a: string; b: string }) {
  pauseError.value = null
  resuming.value = p.id
  try {
    await api.resumePeers(p.a, p.b)
    await store.refresh()
  } catch (e) {
    pauseError.value = errorText(e)
  } finally {
    resuming.value = null
  }
}
</script>

<template>
  <div class="shell" :class="{ 'drawer-open': drawer }">
    <header class="topbar">
      <button
        type="button"
        class="btn link menu-btn"
        :aria-expanded="drawer"
        aria-controls="sidebar"
        @click="drawer = !drawer"
      >
        ☰<span class="visually-hidden">实例列表</span>
      </button>
      <RouterLink to="/" class="brand">Agent OS</RouterLink>
      <LiveCall v-if="session.info?.live" entry="home" :target="store.items.find(i => i.can_manage)" />
      <span class="spacer" />
      <span class="service" :class="{ bad: store.error }" role="status">
        {{ store.error ? `服务无响应：${store.error}` : '服务正常' }}
      </span>
      <label class="theme">
        <span class="visually-hidden">主题</span>
        <select v-model="theme">
          <option v-for="t in THEMES" :key="t.value" :value="t.value">{{ t.label }}</option>
        </select>
      </label>
      <span class="user">{{ session.info?.username }}</span>
      <button type="button" class="btn small" @click="logout">退出</button>
    </header>

    <nav id="sidebar" class="sidebar" aria-label="实例">
      <div class="side-head">
        <h2>实例</h2>
        <RouterLink class="btn small" to="/new">＋新建</RouterLink>
      </div>
      <ul class="inst-list">
        <li v-for="i in store.items" :key="i.id">
          <RouterLink
            :to="{ name: 'conversation', params: { id: i.id } }"
            class="inst"
            :class="{ active: currentId === i.id }"
            :aria-current="currentId === i.id ? 'page' : undefined"
          >
            <span class="inst-name">
              <span v-if="needsAttention(i.state)" class="attn" title="需要处理">▲</span>
              {{ i.name }}
              <span v-if="i.can_manage" class="tag blue" title="管理 Agent">管理</span>
              <span v-if="i.node_id !== 'local'" class="tag" :title="`所属节点 ${i.node_id}`">{{ i.node_id }}</span>
            </span>
            <StateBadge :state="i.state" short />
          </RouterLink>
        </li>
        <li v-if="store.list && store.items.length === 0" class="muted empty">还没有实例</li>
      </ul>
      <p v-if="counts" class="counts muted">
        运行 {{ counts.running }} · 启用 {{ counts.enabled }} · 共 {{ counts.total }}
      </p>
      <div class="side-links">
        <RouterLink to="/archived">已归档</RouterLink>
        <RouterLink to="/accounts">Codex 账号</RouterLink>
        <RouterLink to="/nodes">节点</RouterLink>
        <RouterLink to="/audit">审计记录</RouterLink>
      </div>
    </nav>
    <div v-if="drawer" class="scrim" aria-hidden="true" @click="drawer = false" />

    <main class="main">
      <div v-if="pauses.length" class="banner pauses" role="status">
        <strong>实例间往来已暂停</strong>
        <span v-for="p in pauses" :key="p.id" class="pause">
          {{ p.a_name }} ⇄ {{ p.b_name }}
          <button type="button" class="btn small" :disabled="resuming === p.id" @click="resume(p)">
            恢复往来
          </button>
        </span>
        <span v-if="pauseError" class="error">{{ pauseError }}</span>
      </div>
      <RouterView />
    </main>
  </div>
</template>

<style scoped>
.shell {
  display: grid;
  grid-template-columns: 240px 1fr;
  grid-template-rows: 44px 1fr;
  height: 100%;
}
.topbar {
  grid-column: 1 / -1;
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 0 12px;
  border-bottom: 1px solid var(--border);
  background: var(--bg-soft);
}
.brand {
  font-weight: 600;
  color: var(--text);
  text-decoration: none;
}
.service {
  color: var(--tone-green);
  font-size: 13px;
}
.service.bad {
  color: var(--danger);
}
.user {
  color: var(--text-soft);
}
.menu-btn {
  display: none;
  font-size: 18px;
}
.sidebar {
  border-right: 1px solid var(--border);
  background: var(--bg-soft);
  display: flex;
  flex-direction: column;
  min-height: 0;
  overflow: auto;
}
.side-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  padding: 12px;
}
.inst-list {
  list-style: none;
  margin: 0;
  padding: 0 6px;
  flex: 1;
}
.inst {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 6px 8px;
  border-radius: var(--radius);
  color: var(--text);
  text-decoration: none;
}
.inst:hover {
  background: var(--bg-sunken);
}
.inst.active {
  background: var(--surface);
  box-shadow: inset 3px 0 0 var(--accent);
}
.inst-name {
  font-weight: 500;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.inst :deep(.state) {
  font-size: 12px;
}
.attn {
  color: var(--tone-orange);
}
.empty {
  padding: 8px;
}
.counts {
  padding: 0 12px;
  font-size: 12px;
}
.side-links {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 12px;
  border-top: 1px solid var(--border);
}
.main {
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
.pauses {
  margin: 8px 16px 0;
}
.pause {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}
.error {
  color: var(--danger);
}
.scrim {
  display: none;
}

@media (max-width: 767px) {
  .shell {
    grid-template-columns: 1fr;
  }
  .menu-btn {
    display: inline-flex;
  }
  .user,
  .service {
    display: none;
  }
  .sidebar {
    position: fixed;
    top: 44px;
    bottom: 0;
    left: 0;
    width: 260px;
    z-index: 20;
    transform: translateX(-100%);
    transition: transform 0.15s ease;
  }
  .drawer-open .sidebar {
    transform: none;
  }
  .scrim {
    display: block;
    position: fixed;
    inset: 44px 0 0 0;
    background: rgba(0, 0, 0, 0.35);
    z-index: 10;
  }
}
</style>
