import { describe, expect, it } from 'vitest'
import type { BackendTurnItem, TimelineItem } from '@/api/types'
import { deliveryText, groupBlocks, mergeItems, systemText, terminalLines, terminalText, turnText } from '@/lib/timeline'

const at = '2026-12-17T00:00:00Z'
const msgIn = (seq: number, body = 'hi'): TimelineItem => ({
  type: 'message.in', seq, at, terminal: `[来信] ${body}\n`, body, from: 'console', source: 'console', message_id: `m${seq}`,
})
const script = (seq: number, id: string): TimelineItem => ({
  type: 'script', seq, at, terminal: `root@device:/workspace# echo ${id}\n`, body: `echo ${id}`, script_id: id, epoch: 1, decision: seq, job_id: null, phase: 'done',
})
const obs = (seq: number, id: string, exit = 0): TimelineItem => ({
  type: 'observation', seq, at, terminal: `${id}\n`, script_id: id, job_id: null, stdout: `${id}\n`, stderr: '', exit, signal: null, background: null, truncated: false, truncated_total: null,
})
const out = (seq: number): TimelineItem => ({
  type: 'message.out', seq, at, terminal: '[回复] ok\n', body: 'ok', kind: 'reply', out_id: `o${seq}`, reply_to: null, route: 'console', status: 'delivered',
})

describe('mergeItems', () => {
  it('去重并按 seq 升序，新到的覆盖旧的', () => {
    const a = [msgIn(1), msgIn(3)]
    const b = [msgIn(2), { ...msgIn(3), body: 'new' } as TimelineItem]
    const m = mergeItems(a, b)
    expect(m.map((x) => x.seq)).toEqual([1, 2, 3])
    expect((m[2] as { body: string }).body).toBe('new')
  })
  it('空的新记录原样返回', () => {
    const a = [msgIn(1)]
    expect(mergeItems(a, [])).toBe(a)
  })
})

describe('groupBlocks', () => {
  it('两次消息之间的脚本与观察合并为一个执行过程块', () => {
    const items = [msgIn(1), script(2, 's1'), obs(3, 's1'), script(4, 's2'), obs(5, 's2', 2), out(6)]
    const blocks = groupBlocks(items)
    expect(blocks.map((b) => b.kind)).toEqual(['in', 'exec', 'out'])
    const exec = blocks[1] as Extract<ReturnType<typeof groupBlocks>[number], { kind: 'exec' }>
    expect(exec.scriptCount).toBe(2)
    expect(exec.steps[0]!.observations).toHaveLength(1)
    expect(exec.lastExit).toBe(2)
  })
  it('回复命令的结果归到回复前的执行过程，不另成一块', () => {
    const blocks = groupBlocks([msgIn(1), script(2, 's1'), out(3), obs(4, 's1', 1), msgIn(5)])
    expect(blocks.map((b) => b.kind)).toEqual(['in', 'exec', 'out', 'in'])
    expect(blocks[1]).toMatchObject({ scriptCount: 1, lastExit: 1 })
  })
  it('找不到脚本的观察单独成一步', () => {
    const blocks = groupBlocks([obs(1, 'missing')])
    const exec = blocks[0] as Extract<ReturnType<typeof groupBlocks>[number], { kind: 'exec' }>
    expect(exec.steps[0]!.script).toBeNull()
    expect(exec.scriptCount).toBe(0)
  })
})

describe('Codex 回合', () => {
  const turn = (seq: number, over: Partial<BackendTurnItem> = {}): BackendTurnItem => ({
    type: 'backend.turn', seq, at, terminal: '', request_id: seq, session: 's2', phase: 'completed', final_answer: 'ok',
    delivered: true, out_id: 'o3', reason: null, diagnostic: null, ...over,
  })
  it('放在自己的回复前面，别的回复不动', () => {
    expect(groupBlocks([msgIn(1), out(3), turn(4)]).map((b) => b.kind)).toEqual(['in', 'turn', 'out'])
    expect(groupBlocks([msgIn(1), out(3), turn(4, { out_id: null })]).map((b) => b.kind)).toEqual(['in', 'out', 'turn'])
  })
  it('没有发出的回答写明原因', () => {
    expect(turnText(turn(4))).toBe('已完成')
    expect(turnText(turn(4, { delivered: false, out_id: null, reason: 'no_target' }))).toBe(
      '已完成 · 最终回答没有发出：没有要回复的来信',
    )
    expect(turnText(turn(4, { phase: 'interrupted', delivered: false, reason: 'interrupted' }))).toBe('已中断')
  })
})

describe('终端视图', () => {
  it('按 seq 拼接 terminal 字段', () => {
    const items = [msgIn(1), script(2, 's1'), obs(3, 's1')]
    expect(terminalText(items)).toBe('[来信] hi\nroot@device:/workspace# echo s1\ns1\n')
  })
  it('标出提示符行', () => {
    const lines = terminalLines('root@device:/workspace# ls\na\n')
    expect(lines).toEqual([
      { text: 'root@device:/workspace# ls', prompt: true },
      { text: 'a', prompt: false },
    ])
  })
  it('系统事件去掉方括号', () => {
    expect(systemText({ type: 'system', seq: 1, at, terminal: '[系统已启动]\n', kind: 'booted' })).toBe('系统已启动')
  })
  it('写给模型的回复提醒不显示命令写法', () => {
    const it = { type: 'system' as const, seq: 1, at, terminal: '[用 agent reply --to m1]\n', kind: 'notice', reply_reminder: true }
    expect(systemText(it)).toBe('已提醒 Agent 回复来信')
    expect(systemText({ ...it, unsent: true })).toBe('已提醒 Agent 重新发出回答')
  })
})

it('会话页显示投递失败的原因，成功的回执不再显示旧原因', () => {
  expect(deliveryText({ status: 'failed', error_code: '230002' })).toContain('平台错误码 230002')
  expect(deliveryText({ status: 'failed', error_code: 'chat_unavailable' })).toContain('机器人已离开会话')
  expect(deliveryText({ status: 'failed' })).toBe('发送失败')
  expect(deliveryText({ status: 'delivered', error_code: '230002' })).toBe('已送达')
})
