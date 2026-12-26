<script setup lang="ts">
// 新建与设置共用的实例表单（16）。可选值来自 /api/meta，不显示也不接受密钥。
import { computed } from 'vue'
import type { CodexAccount, Meta, NodeSummary } from '@/api/types'
import CodeEditor from '@/components/CodeEditor.vue'
import { ACCOUNT_STATUS } from '@/lib/codex'
import { utf8Length } from '@/lib/format'
import { ROUTE_NAME, parseRoutes, type InstanceFormState } from '@/lib/instanceForm'
import { ISOLATION_HINTS, isolationLabel, selectable, unavailableLines } from '@/lib/isolation'

const props = defineProps<{
  meta: Meta
  accounts: CodexAccount[]
  /** 接口返回的字段错误，键为字段名，如 `runtime.cpu`。 */
  fieldErrors?: Record<string, string>
  /** 设置页显示“重建后生效”与待应用差异。 */
  editing?: boolean
  pendingRuntime?: boolean
  /** 新建时可选的执行节点（18）。为空时只有本机。 */
  nodes?: NodeSummary[]
}>()
const form = defineModel<InstanceFormState>({ required: true })

const connection = computed(() =>
  props.meta.model_connections.find((c) => c.name === form.value.model_connection),
)

const routeError = computed(() => {
  const list = parseRoutes(form.value.routes)
  const bad = list.find((r) => !ROUTE_NAME.test(r))
  if (bad) return `入口名称无效：${bad}。只能用小写字母、数字和 . _ : -，以字母或数字开头。`
  if (list.includes('console')) return 'console 是保留入口，每个实例都有。'
  if (new Set(list).size !== list.length) return '入口重复。'
  return null
})

/** 新建时列出可用节点；设置页只显示所属节点。 */
const nodeChoices = computed(() => (props.nodes ?? []).filter((n) => n.available))
const node = computed(() => props.nodes?.find((n) => n.id === form.value.node_id))
/** 远端暂时无法上报时，保留实例当前的选择。 */
const baseSystems = computed(() => {
  const current = form.value.runtime.base_system
  const list = node.value?.base_systems ?? (form.value.node_id === 'local' ? props.meta.base_systems : [])
  return props.editing && !list.includes(current) ? [current, ...list] : list
})

/** 运行方式（25）：新建时为所选节点可用的方式，设置页另加实例当前的方式。 */
const isolations = computed(() => selectable(node.value?.isolation, form.value.runtime.isolation, !!props.editing))
const isolationNotes = computed(() => unavailableLines(node.value?.isolation))

function onNode() {
  const list = baseSystems.value
  if (list.length && !list.includes(form.value.runtime.base_system)) form.value.runtime.base_system = list[0]!
  const first = node.value?.isolation.available[0]
  if (!props.editing && first) form.value.runtime.isolation = first
}

const limits = computed(() => props.meta.limits)
const promptBytes = computed(() => utf8Length(form.value.prompt))
const codexChars = computed(() => [...form.value.codex_prompt].length)
const descChars = computed(() => [...form.value.description].length)

const promptIsDefault = computed(() => form.value.prompt === props.meta.default_prompt)

function err(k: string): string | undefined {
  return props.fieldErrors?.[k]
}

function onConnection() {
  const c = connection.value
  if (c && c.models.length && !c.models.includes(form.value.model)) form.value.model = c.models[0]!
}

/** 表单是否可以提交（服务端仍会校验）。 */
const valid = computed(
  () =>
    form.value.name.trim().length > 0 &&
    !routeError.value &&
    form.value.prompt.trim().length > 0 &&
    promptBytes.value <= limits.value.prompt_bytes &&
    codexChars.value <= limits.value.codex_prompt_chars &&
    descChars.value <= limits.value.description_chars &&
    (form.value.backend !== 'codex' || form.value.codex_account !== ''),
)
defineExpose({ valid, onNode })
</script>

<template>
  <div class="instance-form">
    <fieldset class="card">
      <legend>基本信息</legend>
      <div class="field">
        <label for="f-name">显示名</label>
        <input id="f-name" v-model="form.name" type="text" maxlength="64" :aria-invalid="!!err('name')" />
        <span v-if="err('name')" class="error">{{ err('name') }}</span>
      </div>
      <div class="field">
        <label for="f-desc">简介</label>
        <textarea id="f-desc" v-model="form.description" rows="2" :aria-invalid="!!err('description')" />
        <span :class="descChars > limits.description_chars ? 'error' : 'hint'">
          {{ descChars }} / {{ limits.description_chars }} 字。其他实例在通讯录中看到这段介绍。
        </span>
        <span v-if="err('description')" class="error">{{ err('description') }}</span>
      </div>
      <div class="field">
        <label for="f-routes">消息入口</label>
        <input
          id="f-routes"
          v-model="form.routes"
          type="text"
          autocomplete="off"
          placeholder="例如 slack:ops mail"
          :aria-invalid="!!(routeError || err('routes'))"
        />
        <span :class="routeError ? 'error' : 'hint'">
          {{ routeError ?? '多个入口用空格或逗号分隔。管理页对话固定使用 console 入口。' }}
        </span>
        <span v-if="err('routes')" class="error">{{ err('routes') }}</span>
      </div>
      <label class="check">
        <input v-model="form.auto_memory" type="checkbox" />
        自动记忆：对话中途和结束时由实例自己整理记忆
      </label>
    </fieldset>

    <fieldset class="card">
      <legend>模型</legend>
      <div class="field">
        <label for="f-backend">主后端</label>
        <select id="f-backend" v-model="form.backend">
          <option v-for="b in meta.backends" :key="b" :value="b">
            {{ b === 'native' ? '原生（agent-os 自己调用模型）' : b === 'codex' ? 'Codex' : b }}
          </option>
        </select>
        <span v-if="form.backend === 'codex' && !meta.codex.configured" class="error">
          服务没有配置 Codex{{ meta.codex.problem ? `：${meta.codex.problem}` : '' }}。
        </span>
        <span v-if="err('backend')" class="error">{{ err('backend') }}</span>
      </div>
      <div class="field">
        <label for="f-conn">模型连接</label>
        <select id="f-conn" v-model="form.model_connection" @change="onConnection">
          <option v-for="c in meta.model_connections" :key="c.name" :value="c.name">{{ c.name }}</option>
        </select>
        <span class="hint">
          {{ form.backend === 'codex' ? 'Codex 主后端下用于整理记忆和压缩记录。' : '原生后端用它生成每一步。' }}
        </span>
        <span v-if="err('model_connection')" class="error">{{ err('model_connection') }}</span>
      </div>
      <div class="field">
        <label for="f-model">模型名</label>
        <select v-if="connection && connection.models.length" id="f-model" v-model="form.model">
          <option v-for="m in connection.models" :key="m" :value="m">{{ m }}</option>
        </select>
        <input v-else id="f-model" v-model="form.model" type="text" autocomplete="off" />
        <span v-if="err('model')" class="error">{{ err('model') }}</span>
      </div>
      <div v-if="form.backend === 'codex'" class="field">
        <label for="f-account">Codex 账号</label>
        <select id="f-account" v-model="form.codex_account" :aria-invalid="!form.codex_account">
          <option value="" disabled>选择账号</option>
          <option v-for="a in accounts" :key="a.id" :value="a.id">
            {{ a.name || a.id }}（{{ ACCOUNT_STATUS[a.status] ?? a.status }}）
          </option>
        </select>
        <span v-if="!accounts.length" class="hint">
          还没有 Codex 账号，先在 <RouterLink to="/accounts">Codex 账号</RouterLink> 页面添加。
        </span>
        <span v-if="err('codex_account')" class="error">{{ err('codex_account') }}</span>
      </div>
    </fieldset>

    <fieldset class="card">
      <legend>提示词</legend>
      <div class="field">
        <div class="row">
          <span class="label">系统提示词</span>
          <span v-if="promptIsDefault" class="tag">默认</span>
          <span class="spacer" />
          <button
            type="button"
            class="btn small"
            :disabled="promptIsDefault"
            @click="form.prompt = meta.default_prompt"
          >
            恢复默认
          </button>
        </div>
        <CodeEditor v-model="form.prompt" language="markdown" label="系统提示词" min-height="200px" />
        <span :class="promptBytes > limits.prompt_bytes ? 'error' : 'hint'">
          {{ promptBytes }} / {{ limits.prompt_bytes }} 字节。原生后端的每次请求都以它开头。
        </span>
        <span v-if="err('prompt')" class="error">{{ err('prompt') }}</span>
      </div>
      <div v-if="form.backend === 'codex'" class="field">
        <div class="row">
          <span class="label">Codex 补充要求</span>
          <span class="spacer" />
          <button
            type="button"
            class="btn small"
            :disabled="form.codex_prompt === ''"
            @click="form.codex_prompt = ''"
          >
            恢复默认
          </button>
        </div>
        <CodeEditor v-model="form.codex_prompt" language="markdown" label="Codex 补充要求" min-height="120px" />
        <span :class="codexChars > limits.codex_prompt_chars ? 'error' : 'hint'">
          {{ codexChars }} / {{ limits.codex_prompt_chars }} 字。附在 Codex 开发者指令之后，默认为空。
        </span>
        <span v-if="err('codex_prompt')" class="error">{{ err('codex_prompt') }}</span>
      </div>
    </fieldset>

    <fieldset class="card">
      <legend>
        运行设置
        <span v-if="editing" class="tag yellow">重建后生效</span>
      </legend>
      <p v-if="editing && pendingRuntime" class="hint">有待应用的修改，下次重建系统时生效。</p>
      <div class="grid">
        <div class="field">
          <label for="f-node">所属节点</label>
          <select v-if="!editing" id="f-node" v-model="form.node_id" @change="onNode">
            <option v-for="n in nodeChoices" :key="n.id" :value="n.id">{{ n.name }}（{{ n.id }}）</option>
            <option v-if="!nodeChoices.some((n) => n.id === form.node_id)" :value="form.node_id">
              {{ form.node_id }}
            </option>
          </select>
          <input v-else id="f-node" :value="node ? `${node.name}（${node.id}）` : form.node_id" type="text" disabled />
          <span class="hint">{{ editing ? '所属节点创建后不能修改。' : '实例的系统和工作区都在所选节点上。' }}</span>
          <span v-if="err('node_id')" class="error">{{ err('node_id') }}</span>
        </div>
        <div class="field">
          <label for="f-iso">运行方式</label>
          <select id="f-iso" v-model="form.runtime.isolation" :disabled="!isolations.length">
            <option v-for="i in isolations" :key="i" :value="i">{{ isolationLabel(i) }}</option>
          </select>
          <span v-if="form.runtime.isolation" class="hint">
            {{ ISOLATION_HINTS[form.runtime.isolation] }}{{ editing ? '。改运行方式要重建系统，工作区、会话和授权保留。' : '' }}
          </span>
          <span v-for="line in isolationNotes" :key="line" class="hint">{{ line }}</span>
          <span v-if="err('runtime.isolation')" class="error">{{ err('runtime.isolation') }}</span>
        </div>
        <div class="field">
          <label for="f-base">基础系统</label>
          <select id="f-base" v-model="form.runtime.base_system">
            <option v-for="b in baseSystems" :key="b" :value="b">{{ b }}</option>
          </select>
          <span v-if="err('runtime.base_system')" class="error">{{ err('runtime.base_system') }}</span>
        </div>
        <div class="field">
          <label for="f-cpu">CPU（核）</label>
          <input id="f-cpu" v-model.number="form.runtime.cpu" type="number" min="0" max="256" step="any" />
          <span v-if="err('runtime.cpu')" class="error">{{ err('runtime.cpu') }}</span>
        </div>
        <div class="field">
          <label for="f-mem">内存（MB）</label>
          <input id="f-mem" v-model.number="form.runtime.memory_mb" type="number" min="64" max="1048576" step="1" />
          <span v-if="err('runtime.memory_mb')" class="error">{{ err('runtime.memory_mb') }}</span>
        </div>
        <div class="field">
          <label for="f-pids">进程上限</label>
          <input id="f-pids" v-model.number="form.runtime.pids" type="number" min="16" max="65536" step="1" />
          <span v-if="err('runtime.pids')" class="error">{{ err('runtime.pids') }}</span>
        </div>
        <div class="field">
          <label for="f-net">网络</label>
          <select id="f-net" v-model="form.runtime.network">
            <option value="lan">局域网（可访问其他实例和外网）</option>
            <option value="offline">离线</option>
          </select>
          <span v-if="err('runtime.network')" class="error">{{ err('runtime.network') }}</span>
        </div>
      </div>
    </fieldset>
  </div>
</template>

<style scoped>
.instance-form {
  display: flex;
  flex-direction: column;
  gap: 16px;
}
fieldset {
  margin: 0;
}
legend {
  font-weight: 600;
  padding: 0 4px;
  display: flex;
  gap: 8px;
  align-items: center;
}
.check {
  display: flex;
  gap: 6px;
  align-items: center;
}
.grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(180px, 1fr));
  gap: 0 16px;
}
</style>
