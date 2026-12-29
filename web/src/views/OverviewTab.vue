<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { BackendView, WorkspaceUsage } from '@/api/types'
import InstancePages from '@/components/InstancePages.vue'
import StateBadge from '@/components/StateBadge.vue'
import { REQUEST_KIND, REQUEST_PHASE, SESSION_STATUS } from '@/lib/codex'
import { bytes, dateTime, duration } from '@/lib/format'
import { useInstanceContext } from '@/lib/instanceContext'
import { BOOT_REASONS, OPERATION_LABELS, isRunning } from '@/lib/states'
import { usageNote, usageValue } from '@/lib/workspaceUsage'
import { isolationLabel } from '@/lib/isolation'

const ctx = useInstanceContext()
const d = computed(() => ctx.detail.value)
const backend = ref<BackendView | null>(null)
const backendError = ref<string | null>(null)
const interrupting = ref(false)
const now = ref(Date.now())
let timer: ReturnType<typeof setInterval> | null = null
const usage = ref<WorkspaceUsage | null>(null)
const usageError = ref<string | null>(null)
let usageTimer: ReturnType<typeof setInterval> | null = null

// 工作区用量单独请求，60 秒一次，不随详情每 5 秒刷新。
async function loadUsage() {
  try {
    usage.value = await api.workspaceUsage(ctx.id.value)
    usageError.value = null
  } catch (e) {
    usage.value = null
    usageError.value = errorText(e)
  }
}

async function loadBackend() {
  if (d.value?.backend !== 'codex') {
    backend.value = null
    return
  }
  try {
    backend.value = await api.backend(ctx.id.value)
    backendError.value = null
  } catch (e) {
    backendError.value = errorText(e)
  }
}

onMounted(() => {
  void ctx.reload()
  timer = setInterval(() => {
    now.value = Date.now()
    void ctx.reload()
    void loadBackend()
  }, 5000)
  void loadUsage()
  usageTimer = setInterval(() => void loadUsage(), 60000)
})
onBeforeUnmount(() => {
  if (timer) clearInterval(timer)
  if (usageTimer) clearInterval(usageTimer)
})
watch(() => ctx.id.value, () => void loadUsage())
watch(() => d.value?.backend, () => void loadBackend(), { immediate: true })

async function interrupt() {
  interrupting.value = true
  try {
    await api.interrupt(ctx.id.value)
    await loadBackend()
  } catch (e) {
    backendError.value = errorText(e)
  } finally {
    interrupting.value = false
  }
}

const boot = computed(() => {
  const b = d.value?.last_boot
  if (!b) return null
  const reason = String(b.boot.reason ?? '')
  return {
    at: b.at,
    epoch: b.boot.epoch,
    reason: BOOT_REASONS[reason] ?? reason,
    kept: b.boot.system_kept === true,
    jobs: Array.isArray(b.boot.interrupted_jobs) ? (b.boot.interrupted_jobs as string[]) : [],
  }
})

const FIELD: Record<string, string> = {
  base_system: '基础系统',
  cpu: 'CPU',
  memory_mb: '内存（MB）',
  pids: '进程上限',
  network: '网络',
  isolation: '运行方式',
}

function diffValue(field: string, v: unknown): string {
  return field === 'isolation' ? isolationLabel(v as string) : String(v)
}
</script>

<template>
  <div v-if="d" class="page stack">
    <p v-if="d.last_error && (d.state === 'error' || d.state === 'paused')" class="banner error" role="alert">
      <strong>{{ d.state === 'paused' ? '已暂停派发' : '错误' }}</strong>
      {{ d.last_error }}
    </p>
    <p v-else-if="d.last_error && d.state === 'starting'" class="banner" role="status">{{ d.last_error }}</p>
    <p v-if="d.runtime_diff.length" class="banner">
      运行设置有待应用的修改，重建系统后生效：
      <span v-for="x in d.runtime_diff" :key="x.field">
        {{ FIELD[x.field] ?? x.field }} {{ diffValue(x.field, x.applied) }} → {{ diffValue(x.field, x.pending) }}；
      </span>
    </p>

    <div class="cards">
      <div class="card stat"><span class="label">状态</span><StateBadge :state="d.state" /></div>
      <div class="card stat">
        <span class="label">运行时长</span>
        <span>{{ isRunning(d.state) ? duration(d.started_at, now) : '—' }}</span>
      </div>
      <div class="card stat"><span class="label">代次</span><span>第 {{ d.epoch }} 代 · 决策 {{ d.decision }}</span></div>
      <div class="card stat">
        <span class="label">局域网地址</span>
        <span class="mono">{{ d.stats?.lan_address ?? '—' }}</span>
      </div>
      <div class="card stat">
        <span class="label">CPU</span>
        <span>{{ d.stats?.cpu_percent != null ? `${d.stats.cpu_percent.toFixed(1)}%` : '—' }}</span>
        <span class="muted small">上限 {{ d.runtime.cpu }} 核</span>
      </div>
      <div class="card stat">
        <span class="label">内存</span>
        <span>{{ bytes(d.stats?.memory_bytes) }}</span>
        <span class="muted small">上限 {{ d.runtime.memory_mb }} MB</span>
      </div>
      <div class="card stat">
        <span class="label">进程数</span>
        <span>{{ d.stats?.pids ?? '—' }}</span>
        <span class="muted small">上限 {{ d.runtime.pids }}</span>
      </div>
      <div class="card stat" :title="usageError ?? undefined">
        <span class="label">工作区用量</span>
        <span>{{ usageValue(usage) }}</span>
        <span class="muted small">{{ usageNote(usage) }}</span>
      </div>
      <div class="card stat">
        <span class="label">工具版本</span>
        <span class="mono">{{ d.stats?.tools ?? '—' }}</span>
        <span class="muted small">协议 {{ d.stats?.protocol != null ? `v${d.stats.protocol}` : '—' }}</span>
      </div>
      <div class="card stat">
        <span class="label">后台作业</span>
        <span>{{ d.jobs_running }} 个运行中</span>
      </div>
    </div>

    <section class="card">
      <h2>基本信息</h2>
      <dl class="kv">
        <dt>实例 ID</dt><dd class="mono">{{ d.id }}</dd>
        <dt>简介</dt><dd>{{ d.description || '—' }}</dd>
        <dt>主后端</dt><dd>{{ d.backend === 'codex' ? 'Codex' : '原生' }}</dd>
        <dt>模型</dt><dd>{{ d.model_connection }} / {{ d.model }}</dd>
        <dt v-if="d.codex_account">Codex 账号</dt><dd v-if="d.codex_account">{{ d.codex_account }}</dd>
        <dt>消息入口</dt><dd>console<template v-for="r in d.routes" :key="r">、{{ r }}</template></dd>
        <dt>所属节点</dt><dd class="mono">{{ d.node_id }}</dd>
        <dt>固定地址</dt><dd class="mono">{{ d.address ?? '—' }}</dd>
        <dt>运行方式</dt><dd>{{ isolationLabel(d.isolation) }}</dd>
        <dt>基础系统</dt><dd>{{ d.runtime.base_system }} · 网络 {{ d.runtime.network }}</dd>
        <dt>配置修订</dt><dd>{{ d.config_rev }}</dd>
        <dt>创建时间</dt><dd>{{ dateTime(d.created_at) }}</dd>
      </dl>
    </section>

    <InstancePages :instance="d.id" :ports="d.ports" @changed="ctx.reload()" />

    <section class="card">
      <h2>最近一次启动</h2>
      <p v-if="!boot" class="muted">还没有启动过。</p>
      <dl v-else class="kv">
        <dt>时间</dt><dd>{{ dateTime(boot.at) }}</dd>
        <dt>代次</dt><dd>第 {{ boot.epoch }} 代</dd>
        <dt>原因</dt><dd>{{ boot.reason }}</dd>
        <dt>系统</dt><dd>{{ boot.kept ? '保留原系统' : '新的系统' }}</dd>
        <dt>中断的作业</dt><dd>{{ boot.jobs.length ? boot.jobs.join('、') : '无' }}</dd>
      </dl>
    </section>

    <section v-if="d.backend === 'codex'" class="card">
      <div class="row">
        <h2>Codex 会话</h2>
        <span class="spacer" />
        <button
          type="button"
          class="btn small"
          :disabled="interrupting || !backend?.main_session"
          @click="interrupt"
        >
          打断当前回合
        </button>
      </div>
      <p v-if="backendError" class="error">{{ backendError }}</p>
      <template v-if="backend">
        <p v-if="!backend.main_session" class="muted">还没有主会话。</p>
        <dl v-else class="kv">
          <dt>主会话</dt>
          <dd>s{{ backend.main_session.id }} · {{ SESSION_STATUS[backend.main_session.status] ?? backend.main_session.status }} · {{ backend.main_session.backend_version }}</dd>
          <dt>线程</dt><dd class="mono">{{ backend.main_session.thread_id ?? '—' }}</dd>
        </dl>
        <h3 v-if="backend.sub_sessions.length">子会话</h3>
        <table data-mobile="cards" v-if="backend.sub_sessions.length" class="data">
          <thead><tr><th>会话</th><th>状态</th><th>更新时间</th></tr></thead>
          <tbody>
            <tr v-for="s in backend.sub_sessions" :key="s.id">
              <td data-label="会话">s{{ s.id }}</td><td data-label="状态">{{ SESSION_STATUS[s.status] ?? s.status }}</td><td data-label="更新时间">{{ dateTime(s.updated_at) }}</td>
            </tr>
          </tbody>
        </table>
        <h3 v-if="backend.recent_requests.length">最近的请求</h3>
        <table data-mobile="cards" v-if="backend.recent_requests.length" class="data">
          <thead><tr><th>#</th><th>类型</th><th>阶段</th><th>说明</th><th>时间</th></tr></thead>
          <tbody>
            <tr v-for="r in backend.recent_requests" :key="r.id">
              <td data-label="#">{{ r.id }}</td><td data-label="类型">{{ REQUEST_KIND[r.kind] ?? r.kind }}</td><td data-label="阶段">{{ REQUEST_PHASE[r.phase] ?? r.phase }}</td>
              <td data-label="说明">
                <span v-if="r.retrying" class="tag blue" :title="dateTime(r.retrying.at)">正在重试：{{ r.retrying.message }}</span>
                {{ r.diagnostic ?? '' }}
              </td>
              <td data-label="时间">{{ dateTime(r.updated_at) }}</td>
            </tr>
          </tbody>
        </table>
      </template>
    </section>

    <section class="card">
      <h2>最近操作</h2>
      <p v-if="!d.recent_operations.length" class="muted">没有记录。</p>
      <table data-mobile="cards" v-else class="data">
        <thead><tr><th>操作</th><th>结果</th><th>操作者</th><th>开始</th><th>结束</th></tr></thead>
        <tbody>
          <tr v-for="o in d.recent_operations" :key="o.id">
            <td data-label="操作">{{ OPERATION_LABELS[o.kind] ?? o.kind }}<span v-if="o.params.force" class="muted">（强制）</span></td>
            <td data-label="结果">
              <span class="tag" :class="o.phase === 'failed' ? 'red' : o.phase === 'succeeded' ? 'green' : 'blue'">
                {{ o.phase === 'succeeded' ? '成功' : o.phase === 'failed' ? '失败' : o.phase }}
              </span>
              <span v-if="o.error" class="muted"> {{ o.error }}</span>
            </td>
            <td data-label="操作者">{{ o.actor }}</td>
            <td data-label="开始">{{ dateTime(o.started_at) }}</td>
            <td data-label="结束">{{ dateTime(o.finished_at) }}</td>
          </tr>
        </tbody>
      </table>
    </section>
  </div>
</template>

<style scoped>
.cards {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(170px, 1fr));
  gap: 12px;
}
.stat {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 12px;
}
.label {
  font-size: 12px;
  color: var(--text-faint);
}
.small {
  font-size: 12px;
}
.kv {
  display: grid;
  grid-template-columns: max-content 1fr;
  gap: 4px 16px;
  margin: 8px 0 0;
}
.kv dt {
  color: var(--text-faint);
}
.kv dd {
  margin: 0;
  word-break: break-all;
}
h3 {
  margin-top: 12px;
}
.error {
  color: var(--danger);
}
</style>
