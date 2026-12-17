// 实例状态的文字与颜色，与 16 的状态表一致。颜色之外始终显示文字。

import type { InstanceState } from '@/api/types'

export type Tone = 'gray' | 'blue' | 'green' | 'yellow' | 'orange' | 'red'

interface StateInfo {
  label: string
  short: string
  tone: Tone
  busy: boolean
}

const TABLE: Record<InstanceState, StateInfo> = {
  stopped: { label: '已停止', short: '已停止', tone: 'gray', busy: false },
  starting: { label: '正在启动', short: '启动中', tone: 'blue', busy: true },
  waiting: { label: '运行中 · 等待事件', short: '等待事件', tone: 'green', busy: false },
  thinking: { label: '运行中 · 正在请求模型', short: '思考中', tone: 'green', busy: true },
  executing: { label: '运行中 · 正在执行脚本', short: '执行中', tone: 'green', busy: true },
  stopping: { label: '正在停止', short: '停止中', tone: 'yellow', busy: true },
  resetting: { label: '正在重建系统', short: '重建中', tone: 'yellow', busy: true },
  paused: { label: '已暂停派发', short: '已暂停', tone: 'orange', busy: false },
  error: { label: '错误', short: '错误', tone: 'red', busy: false },
}

export function stateInfo(state: string): StateInfo {
  return TABLE[state as InstanceState] ?? { label: state, short: state, tone: 'gray', busy: false }
}

export function isRunning(state: string): boolean {
  return state === 'waiting' || state === 'thinking' || state === 'executing'
}

/** 需要管理员处理：侧栏用 ▲ 标出。 */
export function needsAttention(state: string): boolean {
  return state === 'paused' || state === 'error'
}

/** 发消息时的实际行为，显示在输入框上方（16）。 */
export function deliveryHint(state: string, backend: string, enabled: boolean): string {
  if (!enabled || state === 'stopped' || state === 'error') return '实例已停止，消息在下次启动后送达'
  if (backend === 'codex') {
    if (state === 'thinking' || state === 'executing') return '主会话忙，消息排队，当前回合结束后处理'
    return '发送后立即交给主会话'
  }
  switch (state) {
    case 'waiting':
      return '发送后立即唤醒 Agent'
    case 'thinking':
      return '发送会取消当前生成，Agent 带着新消息重新思考'
    case 'executing':
      return '前台脚本会在宽限期后被打断并转到后台'
    case 'paused':
      return '实例已暂停派发，消息排队，恢复后送达'
    default:
      return '消息排队，实例就绪后送达'
  }
}

export const OPERATION_LABELS: Record<string, string> = {
  start: '启动',
  stop: '停止',
  restart: '重启',
  reset: '重建系统',
  archive: '归档',
}

export const BOOT_REASONS: Record<string, string> = {
  first_start: '首次启动',
  admin_restart: '管理员重启',
  admin_reset: '管理员重建系统',
  host_reboot: '宿主重启',
  agent_reset: 'Agent 重置',
  crash_restart: '故障后重启',
}
