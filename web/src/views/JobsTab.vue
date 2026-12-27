<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { Job, JobOutput } from '@/api/types'
import AppModal from '@/components/AppModal.vue'
import { dateTime } from '@/lib/format'
import { useInstanceContext } from '@/lib/instanceContext'

const ctx = useInstanceContext()
const jobs = ref<Job[]>([])
const error = ref<string | null>(null)
const selected = ref<string | null>(null)
const output = ref<JobOutput['blocks']>([])
const gaps = ref<JobOutput['gaps']>([])
const outputError = ref<string | null>(null)
const confirmCancel = ref<Job | null>(null)
const cancelling = ref(false)
let after: number | undefined
const fetching = ref(false)
const more = ref(false)
let selection = 0
let timer: ReturnType<typeof setInterval> | null = null

const current = computed(() => jobs.value.find((j) => j.job_id === selected.value) ?? null)

async function loadJobs() {
  try {
    jobs.value = (await api.jobs(ctx.id.value)).items
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  }
}

async function loadOutput() {
  const job = selected.value
  if (!job || fetching.value) return
  const token = selection
  fetching.value = true
  try {
    for (let i = 0; i < 50; i++) {
      const page = await api.jobOutput(ctx.id.value, job, after, 500)
      if (token !== selection) return
      output.value = output.value.concat(page.blocks)
      gaps.value = page.gaps
      if (page.next_after !== null) after = page.next_after
      more.value = page.blocks.length === 500 && page.next_after !== null
      if (!more.value) break
    }
    outputError.value = null
  } catch (e) {
    if (token === selection) outputError.value = errorText(e)
  } finally {
    if (token === selection) fetching.value = false
  }
}

watch(selected, () => {
  selection++
  fetching.value = false
  more.value = false
  outputError.value = null
  output.value = []
  gaps.value = []
  after = undefined
  void loadOutput()
})

onMounted(() => {
  void loadJobs()
  timer = setInterval(() => {
    void loadJobs()
    if (current.value?.state === 'running') void loadOutput()
  }, 2000)
})
onBeforeUnmount(() => {
  selection++
  if (timer) clearInterval(timer)
})

async function cancel() {
  const j = confirmCancel.value
  confirmCancel.value = null
  if (!j) return
  cancelling.value = true
  try {
    await api.cancelJob(ctx.id.value, j.job_id)
    await loadJobs()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    cancelling.value = false
  }
}

function stateText(j: Job): string {
  if (j.state === 'running') return '运行中'
  if (j.cancelled_by_admin) return '管理员已取消'
  if (j.exit_code !== null) return `已结束，退出码 ${j.exit_code}`
  if (j.signal) return `已结束，被 ${j.signal} 终止`
  return j.state === 'interrupted' ? '已中断' : j.state
}
</script>

<template>
  <div class="jobs" :class="{ viewing: !!current }">
    <div class="page list">
      <p v-if="error" class="banner error">{{ error }}</p>
      <p v-if="!jobs.length" class="muted">没有后台作业。脚本运行过久或被来信打断时会转为后台作业。</p>
      <table data-mobile="cards" v-else class="data">
        <thead>
          <tr><th>作业</th><th>命令</th><th>状态</th><th>开始</th><th>操作</th></tr>
        </thead>
        <tbody>
          <tr
            v-for="j in jobs"
            :key="j.job_id"
            class="clickable"
            :class="{ selected: selected === j.job_id }"
            tabindex="0"
            @click="selected = j.job_id"
            @keydown.enter.self="selected = j.job_id"
          >
            <td data-label="作业" class="mono">{{ j.job_id }}</td>
            <td data-label="命令" class="mono cmd">{{ j.command }}</td>
            <td data-label="状态">
              <span class="tag" :class="j.state === 'running' ? 'green' : j.exit_code ? 'red' : ''">{{ stateText(j) }}</span>
            </td>
            <td data-label="开始">{{ dateTime(j.started_at) }}</td>
            <td data-label="操作">
              <button
                v-if="j.state === 'running'"
                type="button"
                class="btn small danger"
                :disabled="cancelling"
                @click.stop="confirmCancel = j"
              >
                取消
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </div>

    <aside v-if="current" class="drawer" aria-label="作业输出">
      <div class="row">
        <h2>作业 {{ current.job_id }}</h2>
        <span class="spacer" />
        <button type="button" class="btn small" @click="selected = null">返回作业列表</button>
      </div>
      <p class="mono cmd muted">{{ current.command }}</p>
      <p v-if="outputError" class="error">{{ outputError }}</p>
      <p v-if="gaps.length" class="muted small">
        有 {{ gaps.length }} 段输出未保存（块
        <template v-for="(g, i) in gaps" :key="i">{{ i ? '、' : '' }}{{ g.from }}–{{ g.to }}</template>）
      </p>
      <pre class="out"><template v-for="b in output" :key="b.block"><span :class="{ err: b.stream === 'stderr' }">{{ b.terminal }}</span></template></pre>
      <p v-if="!output.length && !fetching && !outputError" class="muted">暂无可读取的输出。</p>
      <button v-if="more || outputError" type="button" class="btn small" :disabled="fetching" @click="loadOutput">
        {{ outputError ? '重试读取' : '继续加载' }}
      </button>
    </aside>

    <AppModal :open="!!confirmCancel" title="取消作业" @close="confirmCancel = null">
      <p>
        确定取消作业 <code>{{ confirmCancel?.job_id }}</code> 吗？Agent 会在下一批事件中看到“作业被管理员取消”。
      </p>
      <template #footer>
        <button type="button" class="btn" @click="confirmCancel = null">不取消</button>
        <button type="button" class="btn danger solid" @click="cancel">取消作业</button>
      </template>
    </AppModal>
  </div>
</template>

<style scoped>
.jobs {
  display: flex;
  flex: 1;
  min-height: 0;
}
.list {
  flex: 1;
  min-width: 0;
}
.cmd {
  max-width: 360px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
/* 打开输出后左边变窄，开始时间让出位置，命令再截短一些。 */
.viewing .list .cmd {
  max-width: 220px;
}
.viewing .data :is(th, td):nth-child(4) {
  display: none;
}
.data .tag {
  white-space: nowrap;
}
.drawer {
  width: min(520px, 50%);
  border-left: 1px solid var(--border);
  padding: 16px;
  display: flex;
  flex-direction: column;
  min-height: 0;
}
.out {
  flex: 1;
  overflow: auto;
  margin: 0;
  background: var(--term-bg);
  color: var(--term-text);
  padding: 8px;
  border-radius: 4px;
  white-space: pre-wrap;
  word-break: break-word;
}
.err {
  color: #ff9e98;
}
.small {
  font-size: 12px;
}
.error {
  color: var(--danger);
}
@media (max-width: 767px) {
  .jobs {
    flex-direction: column;
  }
  .jobs.viewing .list { display: none; }
  .drawer {
    width: 100%;
    flex: 1;
    border-left: none;
    padding-inline: 10px;
  }
}
</style>
