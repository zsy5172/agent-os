<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api } from '@/api'
import { ApiError, errorText } from '@/api/client'
import type { CodexAccount, ConfigRevision, InstanceDetail, NodeSummary, PromptPreview } from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import InstanceForm from '@/components/InstanceForm.vue'
import InstanceHardware from '@/components/InstanceHardware.vue'
import { dateTime } from '@/lib/format'
import { useInstanceContext } from '@/lib/instanceContext'
import {
  FIELD_LABELS,
  changedFields,
  formFromDetail,
  mergeConflict,
  patchInput,
  setField,
  shortValue,
  type Conflict,
  type InstanceFormState,
} from '@/lib/instanceForm'
import { useInstances } from '@/stores/instances'

const ctx = useInstanceContext()
const store = useInstances()
const nodes = ref<NodeSummary[]>([])
const accounts = ref<CodexAccount[]>([])

/** 读取时的配置及其修订号，保存时作为 If-Match。 */
const base = ref<InstanceFormState | null>(null)
const baseRev = ref(0)
const form = ref<InstanceFormState | null>(null)
const formRef = ref<InstanceType<typeof InstanceForm> | null>(null)
const saving = ref(false)
const error = ref<string | null>(null)
const fieldErrors = ref<Record<string, string>>({})
const notice = ref<string | null>(null)

const conflicts = ref<Conflict[]>([])
const choices = ref<Record<string, 'mine' | 'theirs'>>({})

const dirty = computed(() => !!base.value && !!form.value && changedFields(base.value, form.value).length > 0)
watch(dirty, (d) => ctx.setDirty(d))

function reset(d: InstanceDetail) {
  base.value = formFromDetail(d)
  baseRev.value = d.config_rev
  form.value = formFromDetail(d)
  conflicts.value = []
  fieldErrors.value = {}
}

watch(
  () => ctx.detail.value,
  (d) => {
    // 首次载入或没有本地修改时跟随服务端；有修改时保持表单，保存时按修订号检查冲突。
    if (d && (!base.value || (!dirty.value && d.config_rev !== baseRev.value))) reset(d)
  },
  { immediate: true },
)

async function save() {
  if (!base.value || !form.value) return
  const body = patchInput(base.value, form.value)
  if (!Object.keys(body).length) return
  saving.value = true
  error.value = null
  fieldErrors.value = {}
  try {
    const d = await api.update(ctx.id.value, baseRev.value, body)
    reset(d)
    ctx.detail.value = d
    notice.value = body.runtime ? '已保存。运行设置在下次重建系统时生效。' : '已保存，下一次请求起生效。'
    void store.refresh()
    void loadRevisions()
  } catch (e) {
    if (e instanceof ApiError && e.status === 409 && e.code === 'config_conflict') {
      const theirsDetail = e.current<InstanceDetail>()
      if (theirsDetail) onConflict(theirsDetail)
      else error.value = errorText(e)
    } else if (e instanceof ApiError && e.code === 'invalid_field' && typeof e.body.field === 'string') {
      fieldErrors.value = { [e.body.field]: e.message }
      error.value = '有字段没有通过检查，见下方标红处。'
    } else {
      error.value = errorText(e)
    }
  } finally {
    saving.value = false
  }
}

function onConflict(d: InstanceDetail) {
  const theirs = formFromDetail(d)
  const { merged, conflicts: list } = mergeConflict(base.value!, theirs, form.value!)
  form.value = merged
  base.value = theirs
  baseRev.value = d.config_rev
  ctx.detail.value = d
  conflicts.value = list
  choices.value = Object.fromEntries(list.map((c) => [c.field, 'mine']))
  error.value = list.length
    ? '保存前配置被其他人或管理 Agent 修改过。下面列出双方都改过的字段，选择保留哪一方后再保存。'
    : '保存前配置被修改过，对方改的字段已并入表单，你的修改保留。确认后再次保存。'
}

function applyChoices() {
  if (!form.value) return
  for (const c of conflicts.value) {
    if (choices.value[c.field] === 'theirs') {
      setField(form.value, c.field, c.field === 'routes' ? String(c.theirs) : c.theirs)
    }
  }
  conflicts.value = []
  error.value = null
}

function discard() {
  const d = ctx.detail.value
  if (d) reset(d)
  error.value = null
}

// 预览下一次请求
const preview = ref<PromptPreview | null>(null)
const showPreview = ref(false)
async function openPreview() {
  showPreview.value = true
  preview.value = null
  try {
    preview.value = await api.promptPreview(ctx.id.value)
  } catch (e) {
    showPreview.value = false
    error.value = errorText(e)
  }
}

// 管理权
const managing = ref(false)
async function toggleManager() {
  const d = ctx.detail.value
  if (!d) return
  managing.value = true
  try {
    ctx.detail.value = await api.setManager(ctx.id.value, !d.can_manage)
    void store.refresh()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    managing.value = false
  }
}
const otherManager = computed(() =>
  store.items.find((i) => i.can_manage && i.id !== ctx.id.value) ?? null,
)

// 配置修订
const revisions = ref<ConfigRevision[]>([])
const restoreTarget = ref<ConfigRevision | null>(null)
async function loadRevisions() {
  try {
    revisions.value = (await api.revisions(ctx.id.value)).items
  } catch {
    // 修订列表读取失败不影响表单
  }
}
async function restore() {
  const r = restoreTarget.value
  restoreTarget.value = null
  if (!r) return
  if (dirty.value && !window.confirm('恢复会丢弃表单中未保存的修改，继续吗？')) return
  try {
    const d = await api.restoreRevision(ctx.id.value, r.rev, baseRev.value)
    reset(d)
    ctx.detail.value = d
    notice.value = `已把修订 ${r.rev} 恢复为新修订 ${d.config_rev}。`
    void loadRevisions()
  } catch (e) {
    error.value =
      e instanceof ApiError && e.status === 409 ? '配置刚被修改过，请刷新后再恢复。' : errorText(e)
    void ctx.reload()
  }
}

onMounted(async () => {
  void api.nodes().then((r) => { nodes.value = r.items }).catch((e) => {
    error.value = '无法加载执行节点的基础系统。' + errorText(e)
  })
  void loadRevisions()
  try {
    accounts.value = (await api.accounts()).items
  } catch {
    accounts.value = []
  }
})
onBeforeUnmount(() => ctx.setDirty(false))
</script>

<template>
  <div class="page settings">
    <p v-if="notice" class="banner" role="status">
      {{ notice }}
      <span class="spacer" />
      <button type="button" class="btn link" @click="notice = null">知道了</button>
    </p>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>

    <section v-if="conflicts.length" class="card conflicts" aria-label="配置冲突">
      <h2>选择保留哪一方</h2>
      <table data-mobile="cards" class="data">
        <thead>
          <tr><th>字段</th><th>对方的值</th><th>你的值</th><th>保留</th></tr>
        </thead>
        <tbody>
          <tr v-for="c in conflicts" :key="c.field">
            <td data-label="字段">{{ FIELD_LABELS[c.field] }}</td>
            <td data-label="对方的值" class="mono">{{ shortValue(c.theirs) }}</td>
            <td data-label="你的值" class="mono">{{ shortValue(c.mine) }}</td>
            <td data-label="保留">
              <label><input v-model="choices[c.field]" type="radio" value="theirs" /> 对方</label>
              <label><input v-model="choices[c.field]" type="radio" value="mine" /> 我的</label>
            </td>
          </tr>
        </tbody>
      </table>
      <div class="row">
        <span class="spacer" />
        <button type="button" class="btn primary" @click="applyChoices">应用选择</button>
      </div>
    </section>

    <template v-if="form && ctx.meta.value">
      <InstanceForm
        ref="formRef"
        v-model="form"
        :meta="ctx.meta.value"
        :accounts="accounts"
        :nodes="nodes"
        :field-errors="fieldErrors"
        editing
        :pending-runtime="(ctx.detail.value?.runtime_diff.length ?? 0) > 0"
      />
      <div class="actions row">
        <button type="button" class="btn" @click="openPreview">预览下一次请求</button>
        <span class="spacer" />
        <button type="button" class="btn" :disabled="!dirty || saving" @click="discard">放弃修改</button>
        <button
          type="button"
          class="btn primary"
          :disabled="!dirty || saving || conflicts.length > 0 || !(formRef?.valid ?? true)"
          @click="save"
        >
          {{ saving ? '保存中…' : '保存' }}
        </button>
      </div>
    </template>
    <p v-else class="muted">读取中…</p>

    <section class="card">
      <h2>管理 Agent</h2>
      <p class="muted">
        管理 Agent 可以通过 <code>agent manage</code> 查看和修改其他实例的配置与记忆。同时最多一个实例拥有管理权。
      </p>
      <div class="row">
        <span>{{ ctx.detail.value?.can_manage ? '这个实例拥有管理权。' : '这个实例没有管理权。' }}</span>
        <span class="spacer" />
        <button
          type="button"
          class="btn"
          :disabled="managing || (!ctx.detail.value?.can_manage && !!otherManager)"
          @click="toggleManager"
        >
          {{ ctx.detail.value?.can_manage ? '收回管理权' : '授予管理权' }}
        </button>
      </div>
      <p v-if="!ctx.detail.value?.can_manage && otherManager" class="hint">
        {{ otherManager.name }} 已拥有管理权，先在它的设置页收回。
      </p>
    </section>

    <InstanceHardware :instance="ctx.id.value" />

    <section class="card">
      <h2>配置修订</h2>
      <p v-if="!revisions.length" class="muted">没有修订记录。</p>
      <table data-mobile="cards" v-else class="data">
        <thead>
          <tr><th>修订</th><th>时间</th><th>后端</th><th>模型</th><th>自动记忆</th><th /></tr>
        </thead>
        <tbody>
          <tr v-for="r in revisions" :key="r.rev">
            <td data-label="修订">{{ r.rev }}<span v-if="r.rev === baseRev" class="tag green">当前</span></td>
            <td data-label="时间">{{ dateTime(r.created_at) }}</td>
            <td data-label="后端">{{ r.backend }}</td>
            <td data-label="模型" class="mono">{{ r.model_connection }} / {{ r.model }}</td>
            <td data-label="自动记忆">{{ r.auto_memory ? '开' : '关' }}</td>
            <td data-label="操作">
              <button
                v-if="r.rev !== baseRev"
                type="button"
                class="btn small"
                @click="restoreTarget = r"
              >
                恢复为新修订
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </section>

    <AppModal :open="!!restoreTarget" title="恢复配置修订" @close="restoreTarget = null">
      <p>
        把修订 {{ restoreTarget?.rev }} 的模型、提示词和自动记忆设置恢复为一个新修订。显示名、消息入口和运行设置不变。
      </p>
      <template #footer>
        <button type="button" class="btn" @click="restoreTarget = null">取消</button>
        <button type="button" class="btn primary" @click="restore">恢复</button>
      </template>
    </AppModal>

    <AppModal :open="showPreview" title="下一次请求" wide @close="showPreview = false">
      <p v-if="!preview" class="muted">读取中…</p>
      <template v-else>
        <p class="muted small">
          修订 {{ preview.config_rev }}，{{ preview.backend }}，{{ preview.model_connection }} / {{ preview.model }}
        </p>
        <h3>系统提示词</h3>
        <pre class="preview">{{ preview.system_prompt }}</pre>
        <template v-if="preview.memory_snapshot?.text">
          <h3>记忆快照</h3>
          <pre class="preview">{{ preview.memory_snapshot.text }}</pre>
        </template>
        <template v-if="preview.codex">
          <h3>Codex 指令</h3>
          <pre class="preview">{{ JSON.stringify(preview.codex, null, 2) }}</pre>
        </template>
      </template>
    </AppModal>
  </div>
</template>

<style scoped>
.settings {
  display: flex;
  flex-direction: column;
  gap: 16px;
  max-width: 900px;
}
h2 {
  font-size: 16px;
  margin: 0 0 8px;
}
h3 {
  font-size: 14px;
  margin: 12px 0 4px;
}
.conflicts label {
  margin-right: 8px;
  white-space: nowrap;
}
.preview {
  background: var(--bg-soft);
  padding: 8px;
  border-radius: 4px;
  max-height: 40vh;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-size: 12px;
}
.small {
  font-size: 12px;
}
.hint {
  font-size: 12px;
  color: var(--text-faint);
}
</style>
