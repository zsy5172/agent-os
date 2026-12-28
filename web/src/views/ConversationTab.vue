<script setup lang="ts">
import LiveCall from '@/components/LiveCall.vue'
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import type { SendResult, TimelineItem } from '@/api/types'
import { api } from '@/api'
import BackendTurn from '@/components/BackendTurn.vue'
import ExecBlock from '@/components/ExecBlock.vue'
import MarkdownBody from '@/components/MarkdownBody.vue'
import MessageComposer from '@/components/MessageComposer.vue'
import { bytes, clock, duration } from '@/lib/format'
import { attachmentLine, attachmentUrl, canDownload, fileName, isThumb, mediaKind } from '@/lib/imAttachments'
import { useInstanceContext } from '@/lib/instanceContext'
import { deliveryHint, stateInfo } from '@/lib/states'
import {
  deliveryText,
  OUT_KIND_LABEL,
  groupBlocks,
  systemText,
  terminalLines,
  terminalText,
  unsentText,
} from '@/lib/timeline'
import { useTimeline } from '@/lib/useTimeline'
import { useSession } from '@/stores/session'

type View = 'chat' | 'terminal'
const VIEW_KEY = 'aos-conversation-view'

const ctx = useInstanceContext()
const router = useRouter()
const session = useSession()

const view = ref<View>((localStorage.getItem(VIEW_KEY) as View) === 'terminal' ? 'terminal' : 'chat')
watch(view, (v) => localStorage.setItem(VIEW_KEY, v))

const scroller = ref<HTMLElement | null>(null)
const atBottom = ref(true)
const unseen = ref(false)
const now = ref(Date.now())
const thinkingSince = ref<number | null>(null)
let tick: ReturnType<typeof setInterval> | null = null

const tl = useTimeline(ctx.id, {
  onState: (s) => ctx.applySummary(s),
  onItems: () => {
    if (atBottom.value) void scrollToBottom()
    else unseen.value = true
  },
  onUnauthorized: () => {
    session.clear()
    void router.push({ name: 'login', query: { next: router.currentRoute.value.fullPath } })
  },
})

const blocks = computed(() => groupBlocks(tl.items.value))
const term = computed(() => terminalLines(terminalText(tl.items.value)))
const detail = computed(() => ctx.detail.value)
const state = computed(() => detail.value?.state ?? 'stopped')
const stopped = computed(() => !detail.value?.enabled || state.value === 'stopped')

const hint = computed(() =>
  deliveryHint(state.value, detail.value?.backend ?? 'native', detail.value?.enabled ?? false),
)
const statusLine = computed(() => {
  const parts = [stateInfo(state.value).label]
  const jobs = detail.value?.jobs_running ?? 0
  if (jobs > 0) parts.push(`${jobs} 个后台作业运行中`)
  return parts.join(' · ')
})

watch(
  state,
  (s) => {
    thinkingSince.value = s === 'thinking' ? (thinkingSince.value ?? Date.now()) : null
  },
  { immediate: true },
)

/** Codex 主后端正在进行的回合：会话记录里还没有，执行过程从会话事件读。 */
const liveTurn = ref<{ session: number; request: number } | null>(null)
async function findLiveTurn() {
  if (detail.value?.backend !== 'codex' || state.value !== 'thinking') {
    liveTurn.value = null
    return
  }
  try {
    const b = await api.backend(ctx.id.value)
    const r = b.recent_requests.find(
      (x) => x.kind === 'turn' && x.session_id === b.main_session?.id && ['submitted', 'running'].includes(x.phase),
    )
    liveTurn.value = r && b.main_session ? { session: b.main_session.id, request: r.id } : null
  } catch {
    // 只影响进行中的显示，下次再读。
  }
}
watch([state, () => tl.items.value.length], () => void findLiveTurn(), { immediate: true })

onMounted(() => {
  tick = setInterval(() => {
    now.value = Date.now()
    if (state.value === 'thinking' && !liveTurn.value && now.value % 3000 < 1000) void findLiveTurn()
  }, 1000)
})
onBeforeUnmount(() => tick && clearInterval(tick))

watch(
  () => tl.loading.value,
  async (l) => {
    if (!l) await scrollToBottom()
  },
)
watch(view, () => void scrollToBottom())
// 执行过程的块出现在最下面：原本就在底部时跟着滚下去。
watch(liveTurn, () => atBottom.value && void scrollToBottom())

async function scrollToBottom() {
  await nextTick()
  const el = scroller.value
  if (el) el.scrollTop = el.scrollHeight
  atBottom.value = true
  unseen.value = false
}

async function onScroll() {
  const el = scroller.value
  if (!el) return
  atBottom.value = el.scrollHeight - el.scrollTop - el.clientHeight < 40
  if (atBottom.value) unseen.value = false
  if (el.scrollTop < 60 && tl.hasMore.value && !tl.loadingOlder.value) {
    const before = el.scrollHeight
    const n = await tl.loadOlder()
    if (n > 0) {
      await nextTick()
      el.scrollTop += el.scrollHeight - before
    }
  }
}

function sourceLabel(it: Extract<TimelineItem, { type: 'message.in' }>): string {
  if (it.source === 'console') return it.from === 'admin' || !it.from ? '管理员' : it.from
  if (it.sender_instance) return it.from
  return `${it.from} · ${it.route_label || it.source}`
}

function onSent(r: SendResult) {
  void r
  void scrollToBottom()
}

function genText(g: Extract<TimelineItem, { type: 'generation' }>): string {
  if (g.status === 'ok' && g.delivered === false) return unsentText(g.reason)
  const status: Record<string, string> = {
    cancelled: '生成已取消', failed: '生成失败', error: '生成失败', config: '模型配置错误', not_executed: '未执行',
  }
  const reason: Record<string, string> = { new_message: '收到新消息' }
  const s = status[g.status] ?? `生成 ${g.status}`
  const r = g.reason ? `（${reason[g.reason] ?? g.reason}）` : ''
  return `${s}${r}${g.error ? `：${g.error}` : ''}`
}
</script>

<template>
  <div class="conv">
    <div class="conv-bar">
      <h2 class="visually-hidden">会话</h2>
      <LiveCall v-if="session.info?.live && ctx.detail.value" entry="instance" :target="ctx.detail.value" />
      <span v-if="!tl.connected.value && !tl.loading.value && !tl.error.value" class="muted small">实时更新已断开，正在重连…</span>
      <span class="spacer" />
      <div class="seg" role="group" aria-label="视图">
        <button type="button" :aria-pressed="view === 'chat'" @click="view = 'chat'">对话</button>
        <button type="button" :aria-pressed="view === 'terminal'" @click="view = 'terminal'">终端</button>
      </div>
    </div>

    <div
      ref="scroller"
      class="scroll"
      :class="{ terminal: view === 'terminal' }"
      aria-live="polite"
      aria-relevant="additions"
      @scroll="onScroll"
    >
      <p v-if="tl.error.value" class="banner error" role="alert">
        {{ tl.error.value }}
        <button v-if="tl.hasMore.value" type="button" class="btn" @click="tl.loadOlder">重试读取更早的记录</button>
        <button v-else type="button" class="btn" @click="tl.reload">重新读取会话</button>
      </p>
      <p v-if="tl.loadingOlder.value" class="muted center small">正在加载更早的记录…</p>
      <p v-else-if="!tl.hasMore.value && tl.items.value.length" class="muted center small">没有更早的记录</p>
      <p v-if="tl.loading.value" class="muted center">正在读取会话…</p>
      <p v-else-if="!tl.items.value.length" class="muted center">还没有记录。启动实例后会出现启动通知。</p>

      <pre v-if="view === 'terminal'" class="term" data-testid="terminal"><span
        v-for="(l, i) in term"
        :key="i"
        class="line"
        :class="{ prompt: l.prompt }"
      >{{ l.text }}
</span></pre>

      <ol v-else class="chat">
        <li v-for="b in blocks" :key="b.key" :class="`b-${b.kind}`">
          <template v-if="b.kind === 'in'">
            <div class="bubble me" :class="{ other: b.item.source !== 'console' }">
              <div v-if="b.item.quote" class="quote">引用：{{ b.item.quote }}</div>
              <MarkdownBody :source="b.item.body" />
              <div v-if="b.item.attachments?.length" class="im-atts">
                <template v-for="a in b.item.attachments" :key="a.idx">
                  <a
                    v-if="isThumb(a)"
                    class="im-thumb"
                    :href="attachmentUrl(ctx.id.value, a.digest!)"
                    target="_blank"
                    rel="noopener"
                    :title="attachmentLine(a, bytes)"
                  >
                    <img :src="attachmentUrl(ctx.id.value, a.digest!)" :alt="a.name ?? a.kind" loading="lazy" />
                  </a>
                  <a v-else-if="canDownload(a)" class="im-att" :href="attachmentUrl(ctx.id.value, a.digest!)">
                    {{ attachmentLine(a, bytes) }}
                  </a>
                  <span v-else class="im-att failed">{{ attachmentLine(a, bytes) }}</span>
                </template>
              </div>
            </div>
            <div class="meta">
              <RouterLink
                v-if="b.item.sender_instance"
                :to="{ name: 'conversation', params: { id: b.item.sender_instance } }"
              >{{ sourceLabel(b.item) }}</RouterLink>
              <span v-else>{{ sourceLabel(b.item) }}</span>
              · {{ b.item.message_id }} · {{ clock(b.item.at) }}
              <span v-if="stopped && b.item.source === 'console'" class="muted">· 实例已停止，启动后送达</span>
            </div>
          </template>

          <template v-else-if="b.kind === 'out'">
            <div class="bubble agent" :class="b.item.kind">
              <span v-if="b.item.kind !== 'reply'" class="tag" :class="{ orange: b.item.kind === 'ask' }">
                {{ OUT_KIND_LABEL[b.item.kind] ?? b.item.kind }}
              </span>
              <MarkdownBody :source="b.item.body" />
            </div>
            <div class="meta">
              {{ detail?.name }}
              <template v-if="b.item.reply_to">· 回复 {{ b.item.reply_to }}</template>
              <template v-if="b.item.route">· {{ b.item.route }}</template>
              ·
              <span :class="{ warn: b.item.status === 'unknown' || b.item.status === 'failed' }">
                {{ deliveryText(b.item) }}
              </span>
              · {{ clock(b.item.at) }}
            </div>
          </template>

          <ExecBlock v-else-if="b.kind === 'exec'" :block="b" :instance-id="ctx.id.value" />

          <BackendTurn
            v-else-if="b.kind === 'turn'"
            :instance-id="ctx.id.value"
            :session="Number(b.item.session.slice(1))"
            :request="b.item.request_id"
            :item="b.item"
          />

          <figure v-else-if="b.kind === 'attachment'" class="attachment">
            <img
              v-if="mediaKind(b.item) === 'image'"
              :src="attachmentUrl(ctx.id.value, b.item.digest)"
              :alt="`附件 a${b.item.seq}`"
              loading="lazy"
            />
            <audio
              v-else-if="mediaKind(b.item) === 'audio'"
              :src="attachmentUrl(ctx.id.value, b.item.digest)"
              :aria-label="`附件 a${b.item.seq}`"
              controls
              preload="none"
            />
            <a
              v-else
              class="file"
              :href="attachmentUrl(ctx.id.value, b.item.digest)"
              :download="fileName(b.item.path)"
            >下载 {{ fileName(b.item.path) }}（{{ bytes(b.item.bytes) }}）</a>
            <figcaption class="meta">{{ b.item.terminal?.trim() }}</figcaption>
          </figure>

          <template v-else-if="b.kind === 'generation'">
            <details v-if="b.item.status === 'ok' && b.item.delivered === false && b.item.final_answer" class="unsent">
              <summary class="gen">{{ genText(b.item) }} · {{ clock(b.item.at) }}</summary>
              <MarkdownBody :source="b.item.final_answer" />
            </details>
            <p v-else class="gen" :class="b.item.error ? 'failed' : 'muted'">{{ genText(b.item) }} · {{ clock(b.item.at) }}</p>
          </template>

          <div v-else-if="b.kind === 'system'" class="sys">
            <details v-if="b.item.kind === 'compacted'">
              <summary>{{ clock(b.item.at) }} 较早的记录已压缩，展开查看摘要</summary>
              <pre>{{ b.item.text }}</pre>
            </details>
            <span v-else>{{ clock(b.item.at) }} {{ systemText(b.item) }}</span>
          </div>
        </li>
        <li v-if="liveTurn && state === 'thinking'">
          <BackendTurn
            :key="liveTurn.request"
            :instance-id="ctx.id.value"
            :session="liveTurn.session"
            :request="liveTurn.request"
            live
          />
        </li>
        <li v-if="state === 'thinking'" class="b-gen">
          <div class="bubble agent pending">
            生成中 · 已用 {{ duration(thinkingSince ? new Date(thinkingSince).toISOString() : null, now) }}
          </div>
        </li>
      </ol>
    </div>

    <button v-if="unseen" type="button" class="btn jump" @click="scrollToBottom">有新内容，跳到最新 ↓</button>

    <MessageComposer
      v-if="detail"
      :instance-id="detail.id"
      :name="detail.name"
      :hint="hint"
      :status="statusLine"
      :max-bytes="ctx.meta.value?.limits.message_bytes"
      @sent="onSent"
    />
  </div>
</template>

<style scoped>
.attachment { margin: 0; }
.quote {
  font-size: 12px;
  color: var(--text-soft);
  border-left: 3px solid var(--border);
  padding-left: 6px;
  margin-bottom: 4px;
}
.im-atts { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 6px; }
.im-thumb img {
  display: block;
  max-width: 160px;
  max-height: 120px;
  border-radius: 6px;
  border: 1px solid var(--border);
  object-fit: cover;
}
.im-att { font-size: 12px; padding: 2px 6px; border: 1px solid var(--border); border-radius: 6px; }
.im-att.failed { color: var(--text-soft); border-style: dashed; }
.attachment img { display: block; max-width: min(100%, 23rem); max-height: 16rem; object-fit: contain; }
.attachment audio { display: block; width: min(100%, 23rem); }
.attachment .file { display: inline-block; min-height: 44px; line-height: 44px; overflow-wrap: anywhere; }

.conv {
  position: relative;
  display: flex;
  flex-direction: column;
  min-height: 0;
  flex: 1;
}
.conv-bar {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 24px;
}
.small {
  font-size: 12px;
}
.seg {
  display: inline-flex;
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  overflow: hidden;
}
.seg button {
  border: none;
  background: var(--surface);
  color: var(--text-soft);
  padding: 4px 12px;
  font: inherit;
  cursor: pointer;
}
.seg button[aria-pressed='true'] {
  background: var(--accent);
  color: var(--accent-text);
}
.scroll {
  flex: 1;
  min-height: 0;
  overflow: auto;
  padding: 8px 24px 16px;
}
.scroll.terminal {
  background: var(--term-bg);
}
.center {
  text-align: center;
}
.term {
  margin: 0;
  color: var(--term-text);
  white-space: pre-wrap;
  word-break: break-word;
}
.term .prompt {
  color: var(--term-prompt);
  font-weight: 600;
}
.chat {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.chat > li {
  display: flex;
  flex-direction: column;
}
.b-in {
  align-items: flex-end;
}
.b-out,
.b-gen {
  align-items: flex-start;
}
.bubble {
  max-width: min(680px, 85%);
  padding: 8px 12px;
  border-radius: 12px;
  word-break: break-word;
}
.bubble.me {
  background: var(--bubble-me);
  border-bottom-right-radius: 4px;
}
.bubble.me.other {
  background: var(--bg-sunken);
}
.bubble.agent {
  background: var(--bubble-agent);
  border-bottom-left-radius: 4px;
}
.bubble.agent.progress {
  background: var(--bubble-progress);
  font-size: 13px;
  color: var(--text-soft);
  border: 1px dashed var(--border);
}
.bubble.pending {
  color: var(--text-faint);
  font-style: italic;
}
.bubble .tag {
  margin-bottom: 4px;
}
.meta {
  font-size: 12px;
  color: var(--text-faint);
  margin-top: 2px;
}
.warn {
  color: var(--tone-orange);
}
.gen {
  margin: 0;
  font-size: 12px;
}
.failed {
  color: var(--danger);
  overflow-wrap: anywhere;
}
.unsent {
  color: var(--text-soft);
  border-left: 3px solid var(--border-strong);
  padding-left: 10px;
  overflow-wrap: anywhere;
}
.unsent summary {
  cursor: pointer;
}
.unsent[open] summary {
  margin-bottom: 6px;
}
.sys {
  display: flex;
  justify-content: center;
  font-size: 12px;
  color: var(--text-faint);
  text-align: center;
}
.sys::before,
.sys::after {
  content: '';
  flex: 1;
  border-bottom: 1px solid var(--border);
  margin: auto 12px;
}
.sys details pre {
  text-align: left;
  white-space: pre-wrap;
  max-width: 680px;
}
.jump {
  position: absolute;
  bottom: 150px;
  left: 50%;
  transform: translateX(-50%);
  box-shadow: var(--shadow);
}
@media (max-width: 767px) {
  .conv-bar, .scroll { padding-inline: 10px; }
  .conv-bar { flex-wrap: wrap; }
  .term { white-space: pre; word-break: normal; }
  .bubble :deep(pre) { max-width: 100%; overflow-x: auto; }
}
</style>
