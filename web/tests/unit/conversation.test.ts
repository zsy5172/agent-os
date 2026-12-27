import { afterEach, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import { createPinia } from 'pinia'
import { ref } from 'vue'
import { routerKey } from 'vue-router'
import { INSTANCE_CTX } from '@/lib/instanceContext'
import ConversationTab from '@/views/ConversationTab.vue'

afterEach(() => {
  localStorage.removeItem('aos-conversation-view')
  vi.unstubAllGlobals()
})

const at = '2026-12-17T00:00:00Z'
const answer = { type: 'generation', seq: 2, at, terminal: '', status: 'ok', final_answer: '查看日志' }

async function setup(items: unknown[]) {
  vi.stubGlobal('fetch', async () => Response.json({ items, latest_seq: 2, has_more: false }))
  vi.stubGlobal('EventSource', class extends EventTarget { close() {} })
  const w = mount(ConversationTab, {
    global: {
      plugins: [createPinia()],
      provide: { [routerKey]: {}, [INSTANCE_CTX]: { id: ref('inst'), detail: ref(null) } },
      stubs: { RouterLink: true },
    },
  })
  await flushPromises()
  return w
}

it.each([['delivered', '已送达'], ['held', '已暂停投递']])('自动回复只显示一次，以发件箱状态为准（%s）', async (status, label) => {
  const w = await setup([
    { type: 'message.out', seq: 1, at, terminal: '', body: answer.final_answer, kind: 'reply', out_id: 'r1', status, auto: true },
    { ...answer, out_id: 'r1', delivered: true, reason: null },
    { type: 'generation', seq: 3, at, status: 'ok' },
  ])
  expect(w.findAll('.chat li')).toHaveLength(1)
  expect(w.get('.bubble.agent').text()).toBe(answer.final_answer)
  expect(w.text().split(answer.final_answer)).toHaveLength(2)
  expect(w.text()).toContain(label)
  w.unmount()
})

it.each([
  ['no_target', '没有要回复的来信'],
  ['explicit_reply', '已单独回复或追问'],
  ['peer: archived', '接收实例已归档'],
])('未发的最终回答只在管理员的折叠说明里显示（%s）', async (reason, label) => {
  const w = await setup([{ ...answer, delivered: false, out_id: null, reason, final_answer: '<img src=x>' }])
  expect(w.find('.bubble').exists()).toBe(false)
  expect(w.get('summary').text()).toContain(`最终回答没有发出：${label}`)
  expect(w.get('details').attributes('open')).toBeUndefined()
  expect(w.get('details .md').text()).toBe('<img src=x>')
  expect(w.find('img').exists()).toBe(false)
  await w.get('button[aria-pressed="false"]').trigger('click')
  expect(w.get('[data-testid=terminal]').text()).toBe('')
  w.unmount()
})

it('取消生成和没有正文的记录仅显示说明，不创建回复或空折叠项', async () => {
  const w = await setup([
    { ...answer, seq: 1, status: 'cancelled', reason: 'new_message' },
    { ...answer, delivered: false, reason: 'no_target', final_answer: '' },
  ])
  expect(w.text()).toContain('生成已取消（收到新消息）')
  expect(w.text()).toContain('最终回答没有发出：没有要回复的来信')
  expect(w.text()).not.toContain(answer.final_answer)
  expect(w.find('.bubble, details').exists()).toBe(false)
  w.unmount()
})
