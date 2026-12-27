<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api } from '@/api'
import { ApiError, errorText } from '@/api/client'
import type {
  MemoryEntryInfo,
  MemoryFile,
  MemoryFileName,
  MemoryListing,
  MemorySnapshot,
  MemoryVersion,
} from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import CodeEditor from '@/components/CodeEditor.vue'
import MergeEditor from '@/components/MergeEditor.vue'
import { bytes, dateTime, utf8Length } from '@/lib/format'
import { useInstanceContext } from '@/lib/instanceContext'
import { ENTRY_TYPES, TYPE_LABELS, entryTemplate, groupEntries, truncationOffset, validEntryName } from '@/lib/memory'

const ctx = useInstanceContext()
const listing = ref<MemoryListing | null>(null)
const listError = ref<string | null>(null)
const notice = ref<string | null>(null)
const mobileEditing = ref(false)
const mobileDiff = ref<'mine' | 'disk'>('mine')

// 编辑器状态
const file = ref<MemoryFileName | null>(null)
const content = ref('')
const original = ref('')
const version = ref<string | null>(null)
// 同一文件也可能被重新打开，旧请求即使文件名相同也不能改写新的编辑器。
let selection = 0
const loading = ref(false)
const readFailed = ref(false)
const saving = ref(false)
const editError = ref<string | null>(null)
const warning = ref<string | null>(null)
const conflict = ref<{ current: MemoryFile | null } | null>(null)

const dirty = computed(() => file.value !== null && content.value !== original.value)

watch(dirty, ctx.setDirty, { flush: 'sync' })

const groups = computed(() => groupEntries(listing.value?.entries ?? []))

const fileLabel = computed(() => {
  const f = file.value
  if (!f) return ''
  if (f === 'agents') return 'AGENTS.md'
  if (f === 'index') return 'MEMORY.md'
  return `${f.slice('entries/'.length)}.md`
})

const fileProblem = computed(() => {
  const l = listing.value
  const f = file.value
  if (!l || !f) return null
  if (f === 'agents') return l.agents.problem
  if (f === 'index') return l.index.problem
  return l.entries.find((e) => e.file === f)?.problem ?? null
})

const editable = computed(() => {
  const f = file.value
  if (!f || fileProblem.value || loading.value || readFailed.value) return false
  if (f === 'agents' || f === 'index') return true
  const e = listing.value?.entries.find((x) => x.file === f)
  return e ? e.editable : true
})

const markFrom = computed(() => {
  const l = listing.value?.limits
  if (!l) return null
  if (file.value === 'agents') return truncationOffset(content.value, l.agents_snapshot_bytes)
  if (file.value === 'index')
    return truncationOffset(content.value, l.index_snapshot_bytes, l.index_snapshot_lines)
  return null
})

const overLimit = computed(() => {
  const max = listing.value?.limits.file_bytes
  return max ? utf8Length(content.value) > max : false
})

async function loadListing() {
  try {
    listing.value = await api.memory(ctx.id.value)
    listError.value = null
  } catch (e) {
    listError.value = errorText(e)
  }
}

function confirmDiscard(): boolean {
  return !dirty.value || window.confirm('有未保存的修改，确定放弃吗？')
}

async function open(f: MemoryFileName) {
  if (f === file.value && !readFailed.value) { mobileEditing.value = true; return }
  if (!confirmDiscard()) return
  const current = ++selection
  readFailed.value = false
  mobileEditing.value = true
  mobileDiff.value = 'mine'
  conflict.value = null
  warning.value = null
  editError.value = null
  file.value = f
  loading.value = true
  version.value = null
  original.value = ''
  content.value = ''
  try {
    const r = await api.readMemory(ctx.id.value, f)
    if (current !== selection) return
    content.value = r.content
    original.value = r.content
    version.value = r.sha256
    if (r.lossy) warning.value = '文件含有无效的 UTF-8，已按替换字符显示。保存会改写这些字节。'
  } catch (e) {
    if (current !== selection) return
    if (!(e instanceof ApiError && e.status === 404)) {
      readFailed.value = true
      editError.value = errorText(e)
    }
  } finally {
    if (current === selection) loading.value = false
  }
}

function onInput(v: string) {
  content.value = v
}

async function save(base: string | null = version.value) {
  const f = file.value
  if (!f || !editable.value || overLimit.value || saving.value) return
  const current = selection
  const submitted = content.value
  saving.value = true
  editError.value = null
  try {
    const r = await api.writeMemory(ctx.id.value, f, submitted, base)
    void loadListing()
    if (current !== selection) return
    version.value = r.sha256
    original.value = r.content
    if (content.value === submitted) content.value = r.content
    conflict.value = null
    warning.value = r.snapshot_warning
    notice.value = r.created ? `已创建 ${fileLabel.value}` : `已保存 ${fileLabel.value}`
  } catch (e) {
    if (current !== selection) return
    if (e instanceof ApiError && e.status === 409) {
      conflict.value = { current: (e.body?.current as MemoryFile | null) ?? null }
    } else {
      editError.value = errorText(e)
    }
  } finally {
    saving.value = false
  }
}

function saveMerged() {
  const cur = conflict.value?.current ?? null
  void save(cur ? cur.sha256 : null)
}

function useCurrent() {
  const cur = conflict.value?.current ?? null
  content.value = cur?.content ?? ''
  original.value = content.value
  version.value = cur?.sha256 ?? null
  conflict.value = null
}

// 新建条目
const showNew = ref(false)
const newName = ref('')
const newType = ref<string>('project')
const newError = computed(() => {
  const n = newName.value
  if (!n) return null
  if (!validEntryName(n)) return '只能使用小写字母、数字和连字符，连字符不能在开头、结尾或连续出现，最长 64 个字符。'
  if (listing.value?.entries.some((e) => e.name === n)) return '已有同名条目。'
  return null
})

function openNew() {
  if (!confirmDiscard()) return
  newName.value = ''
  newType.value = 'project'
  showNew.value = true
}

function createEntry() {
  if (!newName.value || newError.value) return
  showNew.value = false
  selection++
  readFailed.value = false
  loading.value = false
  mobileEditing.value = true
  mobileDiff.value = 'mine'
  conflict.value = null
  warning.value = null
  editError.value = null
  file.value = `entries/${newName.value}`
  content.value = entryTemplate(newName.value, newType.value)
  original.value = ''
  version.value = null
}

// 删除条目
const confirmDelete = ref(false)
async function removeEntry() {
  confirmDelete.value = false
  const f = file.value
  if (!f || !version.value || saving.value) return
  const current = selection
  saving.value = true
  try {
    await api.deleteMemory(ctx.id.value, f, version.value)
    void loadListing()
    if (current !== selection) return
    notice.value = `已删除 ${fileLabel.value}`
    file.value = null
    content.value = ''
    original.value = ''
    version.value = null
    conflict.value = null
  } catch (e) {
    if (current !== selection) return
    editError.value =
      e instanceof ApiError && e.status === 409 ? '文件在你打开后被修改过，请重新打开后再删除。' : errorText(e)
  } finally {
    saving.value = false
  }
}

// 整理与自动记忆
const busy = ref(false)
async function tidy() {
  busy.value = true
  try {
    await api.tidy(ctx.id.value)
    notice.value = '已发送整理请求，实例会在下一轮处理。'
  } catch (e) {
    listError.value = errorText(e)
  } finally {
    busy.value = false
  }
}

async function toggleAuto(ev: Event) {
  const l = listing.value
  if (!l) return
  const on = (ev.target as HTMLInputElement).checked
  busy.value = true
  try {
    await api.update(ctx.id.value, l.config_rev, { auto_memory: on })
    notice.value = on ? '已开启自动记忆。' : '已关闭自动记忆。'
    await ctx.reload()
  } catch (e) {
    listError.value =
      e instanceof ApiError && e.status === 409 ? '配置刚被修改过，已刷新，请再试一次。' : errorText(e)
  } finally {
    busy.value = false
    await loadListing()
  }
}

// 对照快照
const snapshot = ref<MemorySnapshot | null>(null)
const showSnapshot = ref(false)
async function openSnapshot() {
  showSnapshot.value = true
  snapshot.value = null
  try {
    snapshot.value = await api.memorySnapshot(ctx.id.value)
  } catch (e) {
    listError.value = errorText(e)
    showSnapshot.value = false
  }
}

// 旧版本
const versions = ref<MemoryVersion[]>([])
const showVersions = ref(false)
async function openVersions() {
  showVersions.value = true
  versions.value = []
  try {
    versions.value = (await api.memoryVersions(ctx.id.value, file.value ?? undefined)).items
  } catch (e) {
    listError.value = errorText(e)
    showVersions.value = false
  }
}

async function loadVersion(v: MemoryVersion) {
  showVersions.value = false
  const target = v.file as MemoryFileName
  if (target !== file.value) {
    await open(target)
    if (file.value !== target) return
  } else if (!confirmDiscard()) return
  if (!editable.value) return
  mobileEditing.value = true
  mobileDiff.value = 'mine'
  conflict.value = null
  content.value = v.content
  notice.value = `已载入 ${dateTime(v.created_at)} 的旧版本，确认后保存。`
}

function entryTitle(e: MemoryEntryInfo): string {
  return e.description ? `${e.name}：${e.description}` : e.name
}

// 离开标签页和关闭页面前的确认由实例页统一处理（setDirty）。
onMounted(() => void loadListing())
onBeforeUnmount(() => {
  selection++
  ctx.setDirty(false)
})
</script>

<template>
  <div class="memory" :class="{ editing: mobileEditing }">
    <aside class="files" aria-label="记忆文件">
      <div class="toolbar">
        <button type="button" class="btn small" @click="openNew">新建条目</button>
        <button type="button" class="btn small" :disabled="busy" @click="tidy">整理记忆</button>
      </div>
      <label class="auto">
        <input
          type="checkbox"
          :checked="listing?.auto_memory ?? false"
          :disabled="busy || !listing"
          @change="toggleAuto"
        />
        自动记忆
      </label>
      <div class="toolbar">
        <button type="button" class="btn small" @click="openSnapshot">对照快照</button>
        <button type="button" class="btn small" @click="openVersions">旧版本</button>
      </div>
      <p v-if="listing?.directory_problem" class="error small">{{ listing.directory_problem }}</p>
      <nav v-if="listing">
        <ul class="list">
          <li>
            <button type="button" class="item" :class="{ active: file === 'agents' }" @click="open('agents')">
              AGENTS.md
              <span v-if="listing.agents.snapshot_truncated" class="tag yellow">快照截断</span>
              <span v-if="!listing.agents.exists" class="muted small">未创建</span>
            </button>
          </li>
          <li>
            <button type="button" class="item" :class="{ active: file === 'index' }" @click="open('index')">
              MEMORY.md
              <span v-if="listing.index.snapshot_truncated" class="tag yellow">快照截断</span>
              <span v-if="!listing.index.exists" class="muted small">未创建</span>
            </button>
          </li>
        </ul>
        <section v-for="g in groups" :key="g.type">
          <h3>{{ g.label }}</h3>
          <ul class="list">
            <li v-for="e in g.items" :key="e.file">
              <button
                type="button"
                class="item"
                :class="{ active: file === e.file }"
                :title="entryTitle(e)"
                @click="open(e.file)"
              >
                <span class="name">{{ e.name }}</span>
                <span v-if="e.problem" class="tag red">有问题</span>
              </button>
            </li>
          </ul>
        </section>
        <p v-if="!listing.entries.length" class="muted small">还没有记忆条目。</p>
      </nav>
    </aside>

    <section class="editor-pane">
      <button type="button" class="btn memory-back" @click="mobileEditing = false">返回记忆文件</button>
      <p v-if="listError" class="banner error">{{ listError }}</p>
      <p v-if="notice" class="banner" role="status">
        {{ notice }}
        <span class="spacer" />
        <button type="button" class="btn link" @click="notice = null">知道了</button>
      </p>

      <p v-if="!file" class="muted">选择左侧的文件查看和编辑。</p>
      <template v-else>
        <div class="row head">
          <h2 class="mono">{{ fileLabel }}</h2>
          <span v-if="dirty" class="tag orange">未保存</span>
          <span class="spacer" />
          <button
            v-if="file.startsWith('entries/') && version"
            type="button"
            class="btn small danger"
            :disabled="saving"
            @click="confirmDelete = true"
          >
            删除条目
          </button>
          <button
            v-if="!conflict"
            type="button"
            class="btn primary"
            :disabled="!dirty || saving || !editable || overLimit"
            @click="save()"
          >
            {{ saving ? '保存中…' : '保存' }}
          </button>
        </div>
        <p v-if="fileProblem" class="banner error">{{ fileProblem }}</p>
        <p v-if="editError" class="banner error">{{ editError }}</p>
        <p v-if="warning" class="banner">{{ warning }}</p>
        <p v-if="overLimit" class="banner error">
          超过单个文件上限 {{ bytes(listing?.limits.file_bytes ?? 0) }}，无法保存。
        </p>
        <p v-if="markFrom !== null" class="banner">
          浅色背景部分超出快照上限，下次装入窗口时会被截断。
        </p>

        <template v-if="conflict">
          <div class="banner" role="alert">
            文件在你打开后被修改过。左侧是磁盘上的当前内容，右侧是你的修改，合并后保存。
            <span class="spacer" />
            <button type="button" class="btn small" :disabled="saving" @click="useCurrent">放弃我的修改</button>
            <button type="button" class="btn small primary" :disabled="saving || !editable || overLimit" @click="saveMerged">
              保存合并结果
            </button>
          </div>
          <MergeEditor
            class="desktop-merge"
            :key="conflict.current?.sha256 ?? 'none'"
            :current="conflict.current?.content ?? ''"
            :mine="content"
            @update:mine="onInput"
          />
          <div class="mobile-merge">
            <div class="row">
              <button type="button" class="btn" :aria-pressed="mobileDiff === 'disk'" @click="mobileDiff = 'disk'">磁盘上的内容</button>
              <button type="button" class="btn" :aria-pressed="mobileDiff === 'mine'" @click="mobileDiff = 'mine'">我的修改</button>
            </div>
            <CodeEditor v-if="mobileDiff === 'disk'" :model-value="conflict.current?.content ?? ''" readonly label="磁盘上的内容" />
            <CodeEditor v-else :model-value="content" label="我的修改" @update:model-value="onInput" />
          </div>
        </template>
        <p v-else-if="loading" class="muted">读取中…</p>
        <button v-else-if="readFailed" type="button" class="btn" @click="open(file)">重新读取</button>
        <CodeEditor
          v-else
          :key="file"
          :model-value="content"
          :readonly="!editable"
          :mark-from="markFrom"
          :label="`${fileLabel} 内容`"
          min-height="360px"
          @update:model-value="onInput"
        />
      </template>
    </section>

    <AppModal :open="showNew" title="新建记忆条目" @close="showNew = false">
      <form id="new-entry" @submit.prevent="createEntry">
        <div class="field">
          <label for="entry-name">名称</label>
          <input
            id="entry-name"
            v-model.trim="newName"
            type="text"
            autocomplete="off"
            :aria-invalid="!!newError"
            aria-describedby="entry-name-hint"
          />
          <span id="entry-name-hint" :class="newError ? 'error' : 'hint'">
            {{ newError ?? '例如 deploy-steps，保存为 entries/deploy-steps.md。' }}
          </span>
        </div>
        <div class="field">
          <label for="entry-type">类型</label>
          <select id="entry-type" v-model="newType">
            <option v-for="t in ENTRY_TYPES" :key="t" :value="t">{{ TYPE_LABELS[t] }}（{{ t }}）</option>
          </select>
        </div>
      </form>
      <template #footer>
        <button type="button" class="btn" @click="showNew = false">取消</button>
        <button type="submit" form="new-entry" class="btn primary" :disabled="!newName || !!newError">
          创建
        </button>
      </template>
    </AppModal>

    <AppModal :open="confirmDelete" title="删除记忆条目" @close="confirmDelete = false">
      <p>确定删除 <code>{{ fileLabel }}</code> 吗？索引中指向它的行会一起删除。</p>
      <template #footer>
        <button type="button" class="btn" @click="confirmDelete = false">取消</button>
        <button type="button" class="btn danger solid" @click="removeEntry">删除</button>
      </template>
    </AppModal>

    <AppModal :open="showSnapshot" title="对照快照" wide @close="showSnapshot = false">
      <p v-if="!snapshot" class="muted">读取中…</p>
      <div v-else class="compare">
        <div>
          <h3>当前窗口的快照</h3>
          <p v-if="!snapshot.window" class="muted">当前窗口还没有装入记忆快照。</p>
          <template v-else>
            <p class="muted small">
              <template v-if="snapshot.window.created_at">{{ dateTime(snapshot.window.created_at) }} 生成</template>
              <template v-if="snapshot.window.digest === snapshot.disk.digest">，与磁盘现状相同</template>
            </p>
            <pre>{{ snapshot.window.text }}</pre>
          </template>
        </div>
        <div>
          <h3>按磁盘现状生成</h3>
          <p class="muted small">
            <template v-if="snapshot.disk.agents_truncated">AGENTS.md 会被截断。</template>
            <template v-if="snapshot.disk.index_truncated">索引会被截断。</template>
          </p>
          <pre>{{ snapshot.disk.text }}</pre>
        </div>
      </div>
    </AppModal>

    <AppModal :open="showVersions" title="旧版本" wide @close="showVersions = false">
      <p class="muted small">管理 Agent 改写或删除记忆前保存的内容。载入后需要你确认保存。</p>
      <p v-if="!versions.length" class="muted">没有旧版本。</p>
      <table data-mobile="cards" v-else class="data">
        <thead>
          <tr><th>文件</th><th>时间</th><th>改写者</th><th>大小</th><th /></tr>
        </thead>
        <tbody>
          <tr v-for="v in versions" :key="v.id">
            <td data-label="文件" class="mono">{{ v.file }}</td>
            <td data-label="时间">{{ dateTime(v.created_at) }}</td>
            <td data-label="改写者">{{ v.actor }}</td>
            <td data-label="大小">{{ bytes(utf8Length(v.content)) }}</td>
            <td data-label="操作"><button type="button" class="btn small" @click="loadVersion(v)">载入编辑器</button></td>
          </tr>
        </tbody>
      </table>
    </AppModal>
  </div>
</template>

<style scoped>
.memory {
  display: flex;
  flex: 1;
  min-height: 0;
}
.files {
  width: 240px;
  flex-shrink: 0;
  border-right: 1px solid var(--border);
  padding: 12px;
  overflow: auto;
}
.toolbar {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
  margin-bottom: 8px;
}
.auto {
  display: flex;
  gap: 6px;
  align-items: center;
  margin-bottom: 8px;
}
h3 {
  font-size: 12px;
  color: var(--text-faint);
  margin: 12px 0 4px;
  font-weight: 500;
}
.list {
  list-style: none;
  margin: 0;
  padding: 0;
}
.item {
  display: flex;
  gap: 6px;
  align-items: center;
  width: 100%;
  border: none;
  background: none;
  color: var(--text);
  font: inherit;
  text-align: left;
  padding: 4px 6px;
  border-radius: 4px;
  cursor: pointer;
}
.item:hover {
  background: var(--bg-soft);
}
.item.active {
  background: var(--bg-sunken);
  font-weight: 500;
}
.name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.editor-pane {
  flex: 1;
  min-width: 0;
  padding: 16px;
  overflow: auto;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.head h2 {
  margin: 0;
  font-size: 16px;
}
.compare {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 12px;
}
.compare pre {
  background: var(--bg-soft);
  padding: 8px;
  border-radius: 4px;
  max-height: 60vh;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-size: 12px;
}
.small {
  font-size: 12px;
}
.error {
  color: var(--danger);
}
.memory-back, .mobile-merge { display: none; }
@media (max-width: 767px) {
  .memory:not(.editing) .editor-pane, .memory.editing .files, .desktop-merge { display: none; }
  .memory-back, .mobile-merge { display: block; }
  .memory .btn, .memory .item { min-height: 44px; }
  .memory .head { flex-wrap: wrap; }
  .editor-pane { min-width: 0; }

  .memory {
    flex-direction: column;
  }
  .files {
    width: 100%;
    border-right: none;
    border-bottom: 1px solid var(--border);
  }
  .compare {
    grid-template-columns: 1fr;
  }
}
</style>
