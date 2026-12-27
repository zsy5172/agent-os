<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { NodeDetail, NodeEndpoints, NodeInvite, NodeInviteText, NodeSummary } from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import NodeHardware from '@/components/NodeHardware.vue'
import { bytes, dateTime } from '@/lib/format'
import { endpointsProblem, inviteStatusText, problemText, relayLines, splitEndpoints, versionNote } from '@/lib/nodes'
import { availableLine, unavailableLines } from '@/lib/isolation'

// 节点页（19）：Main 地址、添加节点、邀请、节点。邀请文本只在对话框里显示一次，不写进本地存储或地址栏。

const nodes = ref<NodeSummary[]>([])
const invites = ref<NodeInvite[]>([])
const endpoints = ref<NodeEndpoints | null>(null)
const error = ref<string | null>(null)
const busy = ref<string | null>(null)
const hardwareNode = ref<NodeSummary | null>(null)
let timer: ReturnType<typeof setInterval> | null = null
let disposed = false

async function load() {
  try {
    const [n, i] = await Promise.all([api.nodes(), api.nodeInvites()])
    nodes.value = n.items
    invites.value = i.items
  } catch (e) {
    error.value = errorText(e)
  }
}

async function loadEndpoints() {
  try {
    endpoints.value = await api.nodeEndpoints()
    endpointText.value = endpoints.value.endpoints.join('\n')
  } catch (e) {
    error.value = errorText(e)
  }
}

onMounted(async () => {
  await Promise.all([load(), loadEndpoints()])
  if (!disposed) timer = setInterval(() => void load(), 5000)
})
onBeforeUnmount(() => {
  disposed = true
  if (timer) clearInterval(timer)
})

// Main 地址
const endpointText = ref('')
const endpointList = computed(() => splitEndpoints(endpointText.value))
const endpointError = computed(() => endpointsProblem(endpointList.value))
const endpointsChanged = computed(
  () => endpointList.value.join('\n') !== (endpoints.value?.endpoints ?? []).join('\n'),
)
async function saveEndpoints() {
  if (endpointError.value) return
  busy.value = 'endpoints'
  error.value = null
  try {
    endpoints.value = await api.setNodeEndpoints(endpointList.value)
    endpointText.value = endpoints.value.endpoints.join('\n')
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

// 添加节点、领取邀请：邀请文本只保存在这个变量里，关闭对话框即丢弃。
const shown = ref<NodeInviteText | null>(null)
const copied = ref(false)
async function addNode() {
  busy.value = 'invite'
  error.value = null
  try {
    shown.value = await api.createNodeInvite()
    copied.value = false
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
async function claim(i: NodeInvite) {
  busy.value = i.id
  error.value = null
  try {
    shown.value = await api.claimNodeInvite(i.id)
    copied.value = false
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
function closeInvite() {
  shown.value = null
  copied.value = false
}
async function copyInvite() {
  if (!shown.value) return
  try {
    await navigator.clipboard.writeText(shown.value.invite)
    copied.value = true
  } catch {
    copied.value = false
  }
}
async function revokeInvite(i: NodeInvite) {
  busy.value = i.id
  error.value = null
  try {
    await api.revokeNodeInvite(i.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
const openInvites = computed(() => invites.value.filter((i) => i.status === 'pending_claim' || i.status === 'ready'))

const renaming = ref<NodeSummary | null>(null)
const nodeName = ref('')
const renameError = ref('')
function editName(n: NodeSummary) {
  renaming.value = n
  nodeName.value = n.name
  renameError.value = ''
}
async function saveName() {
  const n = renaming.value
  if (!n || busy.value || !nodeName.value.trim()) return
  busy.value = n.id
  renameError.value = ''
  try {
    await api.renameNode(n.id, nodeName.value.trim())
    renaming.value = null
    await load()
  } catch (e) {
    renameError.value = errorText(e)
  } finally {
    busy.value = null
  }
}

// 撤销前重新读取所属实例，不能用列表中的数量推测受影响的实例。
const selected = ref<NodeDetail | null>(null)
const revoking = ref(false)
async function showInstances(node: NodeSummary, revoke = false) {
  if (busy.value) return
  error.value = null
  busy.value = node.id
  try {
    const detail = await api.node(node.id, !revoke)
    revoking.value = revoke && detail.kind === 'remote' && detail.status === 'active'
    selected.value = detail
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
async function revokeNode() {
  const n = selected.value
  if (!n || !revoking.value) return
  selected.value = null
  busy.value = n.id
  error.value = null
  try {
    await api.revokeNode(n.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

function capacity(mb: number | null): string {
  return mb == null ? '—' : bytes(mb * 1024 * 1024)
}

const STATUS: Record<string, string> = { active: '正常', revoked: '已撤销', left: '已退出' }
function failedChecks(n: NodeSummary): string {
  // 运行方式的检查另起一行显示（25）。
  return n.checks
    .filter((c) => !c.ok && !c.name.startsWith('isolation:'))
    .map((c) => c.name)
    .join('、')
}
</script>

<template>
  <div class="page nodes">
    <div class="row">
      <h1>节点</h1>
      <span class="spacer" />
      <button
        type="button"
        class="btn primary"
        :disabled="busy === 'invite' || !endpoints?.endpoints.length"
        :title="endpoints?.endpoints.length ? '' : '先设置 Main 地址'"
        @click="addNode"
      >
        添加节点
      </button>
    </div>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>

    <section>
      <h2>Main 地址</h2>
      <p class="muted small">
        节点按顺序连接这些地址。每行一个：<code>host:port</code>（管理页启用 TLS 的监听）或
        <code>wss://host[:port]/node/v1/connect</code>（经反向代理）。
      </p>
      <form @submit.prevent="saveEndpoints">
        <textarea v-model="endpointText" rows="3" class="mono" spellcheck="false" aria-label="Main 地址" />
        <div class="row">
          <span :class="endpointError ? 'error small' : 'muted small'">
            {{ endpointError ?? (endpoints ? `摘要 ${endpoints.digest.slice(0, 12)}` : '') }}
          </span>
          <span class="spacer" />
          <button type="submit" class="btn" :disabled="!!endpointError || !endpointsChanged || busy === 'endpoints'">
            保存
          </button>
        </div>
      </form>
    </section>

    <section v-if="openInvites.length">
      <h2>邀请</h2>
      <table data-mobile="cards" class="data">
        <thead>
          <tr><th>邀请</th><th>状态</th><th>发起</th><th>期限</th><th>操作</th></tr>
        </thead>
        <tbody>
          <tr v-for="i in openInvites" :key="i.id">
            <td data-label="邀请" class="mono small">{{ i.id }}</td>
            <td data-label="状态" class="nowrap">{{ inviteStatusText(i.status) }}</td>
            <td data-label="发起" class="small">{{ i.created_by }}</td>
            <td data-label="期限" class="small">{{ dateTime((i.status === 'ready' ? i.expires_at : i.claim_deadline) ?? '') }}</td>
            <td data-label="操作">
              <div class="ops">
                <button v-if="i.status === 'pending_claim'" type="button" class="btn small" :disabled="busy === i.id" @click="claim(i)">
                  领取
                </button>
                <button type="button" class="btn small danger" :disabled="busy === i.id" @click="revokeInvite(i)">撤销</button>
              </div>
            </td>
          </tr>
        </tbody>
      </table>
    </section>

    <section>
      <h2>节点</h2>
      <table data-mobile="cards" class="data">
        <thead>
          <tr><th>节点</th><th>状态</th><th>在线</th><th>可用</th><th>架构 / 版本</th><th>地址同步</th><th>最后上报</th><th>操作</th></tr>
        </thead>
        <tbody>
          <tr v-for="n in nodes" :key="n.id">
            <td data-label="节点">
              <button type="button" class="btn link" :disabled="!!busy" @click="showInstances(n)">
                {{ n.name }} · {{ n.instances }} 个实例
              </button>
              <div class="muted mono small">{{ n.id }}</div>
            </td>
            <td data-label="状态" class="nowrap">{{ STATUS[n.status] ?? n.status }}</td>
            <td data-label="在线">
              <span class="tag" :class="n.online ? 'green' : ''">{{ n.online ? '在线' : '离线' }}</span>
            </td>
            <td data-label="可用">
              <span class="tag" :class="n.available ? 'green' : 'yellow'">{{ n.available ? '可用' : '不可用' }}</span>
              <div v-if="n.problem" class="small">{{ problemText(n.problem) }}</div>
              <div v-if="failedChecks(n)" class="small error">检查未通过：{{ failedChecks(n) }}</div>
              <div v-if="n.isolation" class="small">运行方式{{ availableLine(n.isolation) }}</div>
              <div v-for="line in unavailableLines(n.isolation)" :key="line" class="small muted">{{ line }}</div>
              <div v-if="n.kvm_hint" class="small warn">
                Main 所在机器不支持虚拟机。模型密钥和各节点身份都在这台机器上，建议换一台支持 KVM 的机器，或关闭本机执行、把实例放到其他节点。
              </div>
              <div v-for="line in relayLines(n.relay)" :key="line" class="small muted">{{ line }}</div>
            </td>
            <td data-label="架构 / 版本" class="small">
              {{ n.arch ?? '—' }} / {{ n.version ?? '—' }}
              <div v-if="versionNote(n, nodes)" class="muted">{{ versionNote(n, nodes) }}</div>
            </td>
            <td data-label="地址同步" class="nowrap">{{ n.kind === 'local' ? '—' : n.endpoints_synced ? '已同步' : '未同步' }}</td>
            <td data-label="最后上报" class="small">{{ n.last_seen_at ? dateTime(n.last_seen_at) : '—' }}</td>
            <td data-label="操作">
              <div class="ops">
                <button type="button" class="btn small" :disabled="!!busy" @click="editName(n)">改名</button>
                <button v-if="n.status === 'active'" type="button" class="btn small" @click="hardwareNode = n">
                  硬件
                </button>
                <button
                  v-if="n.kind === 'remote' && n.status === 'active'"
                  type="button"
                  class="btn small danger"
                  :disabled="!!busy"
                  @click="showInstances(n, true)"
                >
                  撤销
                </button>
              </div>
            </td>
          </tr>
        </tbody>
      </table>
    </section>

    <AppModal :open="!!shown" title="添加节点" @close="closeInvite">
      <template v-if="shown">
        <p>在要加入的机器上安装 agent-os 后执行下面的命令，按提示粘贴邀请：</p>
        <pre class="mono">sudo agent-os node join</pre>
        <p>邀请只显示这一次，{{ dateTime(shown.expires_at) }} 之前有效。关闭后不再显示。</p>
        <textarea class="mono invite" readonly rows="4" :value="shown.invite" aria-label="邀请" />
        <p v-if="copied" class="muted small">已复制。</p>
      </template>
      <template #footer>
        <button type="button" class="btn" @click="copyInvite">复制邀请</button>
        <button type="button" class="btn primary" @click="closeInvite">关闭</button>
      </template>
    </AppModal>

    <AppModal :open="!!renaming" title="修改节点名称" @close="!busy && (renaming = null)">
      <form id="rename-node" @submit.prevent="saveName">
        <label>节点名称 <input v-model="nodeName" required :disabled="!!busy" /></label>
        <p class="muted small">仅修改显示名称，节点 ID 保持为 {{ renaming?.id }}。</p>
        <p v-if="renameError" class="error" role="alert">{{ renameError }}</p>
      </form>
      <template #footer>
        <button type="button" class="btn" :disabled="!!busy" @click="renaming = null">取消</button>
        <button type="submit" form="rename-node" class="btn primary" :disabled="!!busy || !nodeName.trim()">保存</button>
      </template>
    </AppModal>

    <AppModal :open="!!hardwareNode" :title="`硬件 · ${hardwareNode?.name ?? ''}`" wide @close="hardwareNode = null">
      <NodeHardware v-if="hardwareNode" :node="hardwareNode.id" />
    </AppModal>

    <AppModal :open="!!selected" :title="revoking ? '撤销节点' : '所属实例'" @close="selected = null">
      <template v-if="selected">
        <p>{{ selected.name }}（{{ selected.id }}）</p>
        <p v-if="revoking" class="warn">
          撤销后节点会立即断开，远端进程可能仍在运行。要重新加入须用新的邀请。
        </p>
        <template v-else>
          <div v-if="selected.machine">
            <div>处理器 {{ selected.machine.cpus ?? '—' }} 核 · 1 分钟负载 {{ selected.machine.load ?? '—' }}</div>
            <div>可用内存 {{ capacity(selected.machine.memory_free_mb) }} / {{ capacity(selected.machine.memory_mb) }}</div>
            <div>可用磁盘 {{ capacity(selected.machine.disk_free_mb) }} / {{ capacity(selected.machine.disk_mb) }}</div>
            <div v-if="selected.kind === 'remote' && selected.latency_ms != null">往返延迟 {{ selected.latency_ms }} ms</div>
          </div>
          <p v-else class="muted">暂时无法获取机器资源。</p>
          <p v-if="selected.allocated" class="small muted">
            运行中实例的配额合计 {{ selected.allocated.cpu }} 核、{{ capacity(selected.allocated.memory_mb) }} 内存
          </p>
        </template>
        <p v-if="!selected.instance_list.length" class="muted">该节点下没有实例。</p>
        <ul v-else>
          <li v-for="instance in selected.instance_list" :key="instance.id">
            <RouterLink :to="{ name: 'overview', params: { id: instance.id } }">{{ instance.name }}</RouterLink>
            <span v-if="instance.archived" class="tag">已归档</span>
            <span class="small muted mono">{{ instance.id }}</span>
          </li>
        </ul>
      </template>
      <template #footer>
        <button type="button" class="btn" @click="selected = null">{{ revoking ? '取消' : '返回' }}</button>
        <button v-if="revoking" type="button" class="btn danger solid" @click="revokeNode">撤销</button>
      </template>
    </AppModal>
  </div>
</template>

<style scoped>
h1 {
  font-size: 20px;
}
h2 {
  font-size: 16px;
  margin: 20px 0 8px;
}
textarea {
  width: 100%;
  box-sizing: border-box;
}
.invite {
  word-break: break-all;
}
.ops {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}
.small {
  font-size: 12px;
}
.nowrap,
.data .tag {
  white-space: nowrap;
}
.error {
  color: var(--danger);
}
.warn {
  background: var(--warn-bg);
  border: 1px solid var(--warn-border);
  border-radius: 4px;
  padding: 4px 6px;
  margin-top: 4px;
}
</style>
