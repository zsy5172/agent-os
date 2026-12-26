// Codex 账号、会话和请求状态的中文名，几个页面共用。
export const ACCOUNT_STATUS: Record<string, string> = {
  ready: '已登录',
  logged_out: '未登录',
  pending: '等待登录',
  error: '出错',
}

export const SESSION_STATUS: Record<string, string> = {
  idle: '空闲',
  running: '进行中',
  blocked: '暂停',
  detached: '实例换代后未接回',
  closing: '正在关闭',
  closed: '已关闭',
  handed_off: '已交接',
}

export const REQUEST_KIND: Record<string, string> = { turn: '回合', steer: '追加' }

export const REQUEST_PHASE: Record<string, string> = {
  pending: '等待发出',
  submitted: '已发出',
  running: '进行中',
  completed: '已完成',
  interrupted: '已中断',
  failed: '失败',
  unknown: '结果未知',
}
