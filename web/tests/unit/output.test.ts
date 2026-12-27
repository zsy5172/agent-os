import { afterEach, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import { createPinia } from 'pinia'
import { ref } from 'vue'
import { api } from '@/api'
import type { Job, ObservationItem } from '@/api/types'
import { INSTANCE_CTX } from '@/lib/instanceContext'
import AccountsView from '@/views/AccountsView.vue'
import NodesView from '@/views/NodesView.vue'
import JobsTab from '@/views/JobsTab.vue'
import ObservationView from '@/components/ObservationView.vue'

afterEach(() => {
  vi.restoreAllMocks()
  vi.useRealTimers()
})

const job = { job_id: 'j1', state: 'done', exit_code: 0 } as Job
const block = { block: 3, stream: 'stderr', data: '\x1b[31m错误', terminal: '^[[31m错误' }
const gaps = [{ from: 1, to: 2 }]

function observation() {
  const item = {
    job_id: 'j1', stdout: '预览\x1b\t\x7f\x85', stderr: '尾\r', truncated: true, truncated_total: 90000,
  } as ObservationItem
  return mount(ObservationView, { props: { instanceId: 'i1', item } })
}

it('原始预览和读取全文都按终端格式显示，缺块时保留提示', async () => {
  vi.spyOn(api, 'jobOutput').mockResolvedValue({ job, blocks: [block], gaps, next_after: 3 })
  const w = observation()
  expect(w.get('pre').element.textContent).toBe('预览^[\t^?<U+0085>')
  expect(w.get('pre.err').text()).toBe('尾^M')
  await w.get('button').trigger('click')
  await flushPromises()
  expect(w.get('pre.err').text()).toBe(block.terminal)
  expect(w.text()).toContain('1–2')
  expect(w.text()).toContain('已截断')
  w.unmount()
})

it('没有可用输出时保留预览并可重试，读到完整输出才去掉截断提示', async () => {
  vi.spyOn(api, 'jobOutput')
    .mockResolvedValueOnce({ job, blocks: [], gaps, next_after: null })
    .mockResolvedValueOnce({ job, blocks: [block], gaps: [], next_after: 3 })
  const w = observation()
  await w.get('button').trigger('click')
  await flushPromises()
  expect(w.text()).toContain('预览^[')
  expect(w.text()).toContain('没有可读取的作业输出')
  expect(w.text()).toContain('已截断')
  await w.get('button').trigger('click')
  await flushPromises()
  expect(w.text()).not.toContain('已截断')
  expect(w.text()).not.toContain('输出不完整')
  expect(w.get('pre.err').text()).toBe(block.terminal)
  w.unmount()
})

it('作业抽屉显示转义后的输出和缺失范围', async () => {
  vi.spyOn(api, 'jobs').mockResolvedValue({ items: [job] })
  vi.spyOn(api, 'jobOutput').mockResolvedValue({ job, blocks: [block], gaps, next_after: 3 })
  const w = mount(JobsTab, {
    global: { provide: { [INSTANCE_CTX]: { id: ref('i1') } }, stubs: { AppModal: true } },
  })
  await flushPromises()
  await w.get('tbody tr').trigger('click')
  await flushPromises()
  expect(w.get('aside pre').text()).toBe(block.terminal)
  expect(w.get('aside').text()).toContain('1–2')
  w.unmount()
})

it.each([AccountsView, NodesView])('初次加载期间切换页面不会留下轮询定时器', async (view) => {
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
  vi.spyOn(api, 'meta').mockRejectedValue(new Error('offline'))
  vi.spyOn(api, 'accounts').mockResolvedValue({ items: [] })
  vi.spyOn(api, 'nodes').mockResolvedValue({ items: [] })
  vi.spyOn(api, 'nodeInvites').mockResolvedValue({ items: [] })
  vi.spyOn(api, 'nodeEndpoints').mockRejectedValue(new Error('offline'))
  const w = mount(view, { global: { plugins: [createPinia()], stubs: { AppModal: true } } })
  w.unmount()
  await flushPromises()
  expect(vi.getTimerCount()).toBe(0)
})
