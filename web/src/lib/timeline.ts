// 会话记录的合并与对话视图的分组（见 admin-frontend.md 的“对话视图”）。纯函数，单独测试。

import type {
  AttachmentItem,
  BackendTurnItem,
  GenerationItem,
  JobItem,
  MessageInItem,
  MessageOutItem,
  ObservationItem,
  ScriptItem,
  SystemItem,
  TimelineItem,
} from '@/api/types'

/** 按 seq 合并两组记录：去重、升序。已有的项以新到的为准。 */
export function mergeItems(existing: TimelineItem[], incoming: TimelineItem[]): TimelineItem[] {
  if (incoming.length === 0) return existing
  const map = new Map<number, TimelineItem>()
  for (const it of existing) map.set(it.seq, it)
  for (const it of incoming) map.set(it.seq, it)
  return [...map.values()].sort((a, b) => a.seq - b.seq)
}

/** 终端视图：各项的 terminal 字段按 seq 依次拼接。 */
export function terminalText(items: TimelineItem[]): string {
  let out = ''
  for (const it of items) out += it.terminal ?? ''
  return out
}

export interface ScriptStep {
  script: ScriptItem | null
  observations: ObservationItem[]
}

export type Block =
  | { kind: 'in'; key: string; item: MessageInItem }
  | { kind: 'out'; key: string; item: MessageOutItem }
  | { kind: 'attachment'; key: string; item: AttachmentItem }
  | { kind: 'system'; key: string; item: SystemItem }
  | { kind: 'turn'; key: string; item: BackendTurnItem }
  | { kind: 'generation'; key: string; item: GenerationItem }
  | {
      kind: 'exec'
      key: string
      steps: ScriptStep[]
      jobs: JobItem[]
      scriptCount: number
      lastExit: number | null
      lastSignal: string | null
      at: string
    }

function lastResult(steps: ScriptStep[]): { exit: number | null; signal: string | null } {
  for (let i = steps.length - 1; i >= 0; i--) {
    const obs = steps[i].observations
    if (obs.length > 0) {
      const o = obs[obs.length - 1]
      return { exit: o.exit, signal: o.background ? 'background' : o.signal }
    }
  }
  return { exit: null, signal: null }
}

/**
 * 两次来信或回复之间的脚本、观察和作业合并为一个“执行过程”块。
 * 观察按 script_id 挂到对应脚本下，找不到脚本的单独成一步。
 * 回复命令写出的回复排在它自己的观察之前，这条观察归到回复前的那一块。
 */
export function groupBlocks(items: TimelineItem[]): Block[] {
  const blocks: Block[] = []
  type Exec = Extract<Block, { kind: 'exec' }>
  let exec: Exec | null = null
  const owner = new Map<string, { block: Exec; step: ScriptStep }>()

  const settle = (e: Exec) => {
    const r = lastResult(e.steps)
    e.lastExit = r.exit
    e.lastSignal = r.signal
    e.scriptCount = e.steps.filter((s) => s.script).length
  }
  const flush = () => {
    if (!exec) return
    settle(exec)
    blocks.push(exec)
    exec = null
  }
  const ensure = (it: TimelineItem) => {
    if (!exec) {
      exec = {
        kind: 'exec',
        key: `exec-${it.seq}`,
        steps: [],
        jobs: [],
        scriptCount: 0,
        lastExit: null,
        lastSignal: null,
        at: it.at,
      }
    }
    return exec
  }

  for (const it of items) {
    switch (it.type) {
      case 'script': {
        const step: ScriptStep = { script: it, observations: [] }
        const block = ensure(it)
        block.steps.push(step)
        owner.set(it.script_id, { block, step })
        break
      }
      case 'observation': {
        const own = owner.get(it.script_id)
        if (!own) {
          ensure(it).steps.push({ script: null, observations: [it] })
          break
        }
        own.step.observations.push(it)
        if (own.block !== exec) settle(own.block)
        break
      }
      case 'job': {
        ensure(it).jobs.push(it)
        break
      }
      case 'message.in':
        flush()
        blocks.push({ kind: 'in', key: `in-${it.seq}`, item: it })
        break
      case 'message.out':
        flush()
        blocks.push({ kind: 'out', key: `out-${it.seq}`, item: it })
        break
      case 'attachment':
        flush()
        blocks.push({ kind: 'attachment', key: `img-${it.seq}`, item: it })
        break
      case 'generation':
        // 成功的脚本或回复由 script、message.out 展示。未发出的回答只作管理记录。
        if (it.status === 'ok' && it.delivered !== false) break
        flush()
        blocks.push({ kind: 'generation', key: `gen-${it.seq}`, item: it })
        break
      case 'system':
        flush()
        blocks.push({ kind: 'system', key: `sys-${it.seq}`, item: it })
        break
      case 'backend.turn': {
        flush()
        const turn: Block = { kind: 'turn', key: `turn-${it.seq}`, item: it }
        // 回合在回复写出之后才记录：放到它自己的回复前面，先看做了什么，再看回答。
        const prev = blocks[blocks.length - 1]
        if (it.out_id && prev?.kind === 'out' && prev.item.out_id === it.out_id) blocks.splice(-1, 0, turn)
        else blocks.push(turn)
        break
      }
      default:
        break
    }
  }
  flush()
  return blocks
}

/** 系统事件的单行文字：终端渲染结果去掉外层方括号。写给模型的回复提醒只说明做了什么。 */
export function systemText(item: SystemItem): string {
  if (item.reply_reminder) return item.unsent ? '已提醒 Agent 重新发出回答' : '已提醒 Agent 回复来信'
  const t = (item.terminal ?? '').trim()
  if (t.startsWith('[') && t.endsWith(']') && !t.includes('\n')) return t.slice(1, -1)
  return t || item.text || item.kind
}

const TURN_PHASE: Record<string, string> = {
  completed: '已完成',
  failed: '失败',
  interrupted: '已中断',
  unknown: '结果未知',
}
const TURN_REASON: Record<string, string> = {
  explicit_reply: '已单独回复或追问',
  no_target: '没有要回复的来信',
  ambiguous: '几个人的来信都在等回复，分不清回答哪一封',
  message_missing: '原来信已不存在',
  instance_missing: '实例已不存在',
  'peer: not_found': '接收实例不存在',
  'peer: archived': '接收实例已归档',
  'peer: too_large': '消息超过大小限制',
  'peer: self_message': '不能给自己发消息',
  'peer: empty': '消息正文为空',
  'peer: idempotency_conflict': '消息标识冲突',
  no_single_final_answer: '没有唯一的最终回答',
  epoch_changed: '实例已换代',
  decision_changed: '主后端或会话已更换',
  not_main_session: '主后端或会话已更换',
}

export function unsentText(reason?: string | null): string {
  return reason ? `最终回答没有发出：${TURN_REASON[reason] ?? reason}` : '最终回答没有发出'
}

/** 回合的一行说明。最终回答没有发出时写明原因。 */
export function turnText(it: BackendTurnItem): string {
  const parts = [TURN_PHASE[it.phase] ?? it.phase]
  if (it.phase === 'completed' && !it.delivered && it.reason) {
    parts.push(unsentText(it.reason))
  }
  if (it.diagnostic) parts.push(it.diagnostic)
  return parts.join(' · ')
}

export function isPromptLine(line: string): boolean {
  return line.startsWith('root@device:')
}

/** 终端文字按行拆分，标出提示符行。 */
export function terminalLines(text: string): { text: string; prompt: boolean }[] {
  const lines = text.split('\n')
  if (lines.length > 0 && lines[lines.length - 1] === '') lines.pop()
  return lines.map((l) => ({ text: l, prompt: isPromptLine(l) }))
}

export const OUT_KIND_LABEL: Record<string, string> = {
  reply: '回复',
  progress: '进度',
  ask: '提问',
}

const DELIVERY_LABEL: Record<string, string> = {
  queued: '排队中',
  held: '已暂停投递',
  delivered: '已送达',
  unknown: '结果未知',
}

const FAILURE_REASON: Record<string, string> = {
  chat_unavailable: '机器人已离开会话',
  update_exhausted: '已超过进度更新次数或时限',
  no_target: '找不到待更新的消息',
  bad_chat_key: '会话标识无效',
}

export function deliveryText(item: Pick<MessageOutItem, 'status' | 'error_code'>): string {
  if (item.status !== 'failed') return DELIVERY_LABEL[item.status] ?? item.status
  const code = item.error_code
  if (!code) return '发送失败'
  return `发送失败：${FAILURE_REASON[code] ?? `平台错误码 ${code}`}`
}
