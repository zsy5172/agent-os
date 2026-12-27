import { afterEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import MessageComposer from '@/components/MessageComposer.vue'
import { clearDrafts } from '@/lib/drafts'

afterEach(() => {
  vi.unstubAllGlobals()
  clearDrafts()
})

function setup(responses: Array<() => Response | Promise<Response>>) {
  const fn = vi.fn(async () => responses.shift()!())
  vi.stubGlobal('fetch', fn)
  const w = mount(MessageComposer, {
    props: { instanceId: 'inst-1', name: '日报', hint: '发送后立即唤醒 Agent', status: '等待事件', maxBytes: 10 },
  })
  return { w, fn }
}
const ok = () => new Response(JSON.stringify({ message_id: 'm', seq: 3, duplicate: false }), { status: 200 })
const bodyOf = (fn: ReturnType<typeof vi.fn>, i: number) =>
  JSON.parse((fn.mock.calls[i] as unknown as [string, RequestInit])[1].body as string) as { client_msg_id: string; body: string }

describe('MessageComposer', () => {
  it('Ctrl+Enter 发送，成功后清空并通知', async () => {
    const { w, fn } = setup([ok])
    const ta = w.get('textarea')
    await ta.setValue('你好')
    await ta.trigger('keydown', { key: 'Enter', ctrlKey: true })
    await flushPromises()
    expect(fn).toHaveBeenCalledOnce()
    expect(bodyOf(fn, 0).body).toBe('你好')
    expect((ta.element as HTMLTextAreaElement).value).toBe('')
    expect(w.emitted('sent')).toHaveLength(1)
  })

  it('普通 Enter 不发送', async () => {
    const { w, fn } = setup([ok])
    await w.get('textarea').setValue('x')
    await w.get('textarea').trigger('keydown', { key: 'Enter' })
    await flushPromises()
    expect(fn).not.toHaveBeenCalled()
  })

  it('失败后重试沿用同一个 client_msg_id', async () => {
    const { w, fn } = setup([() => Promise.reject(new TypeError('net')), ok])
    await w.get('textarea').setValue('hi')
    await w.get('form').trigger('submit')
    await flushPromises()
    expect(w.text()).toContain('可以重试')
    await w.get('form').trigger('submit')
    await flushPromises()
    expect(fn).toHaveBeenCalledTimes(2)
    expect(bodyOf(fn, 0).client_msg_id).toBe(bodyOf(fn, 1).client_msg_id)
  })

  it.each([true, false])('发送期间修改的草稿会保留，独立发送（上次成功：%s）', async (success) => {
    let finish!: () => void
    const response = new Promise<Response>((resolve, reject) => {
      finish = () => success ? resolve(ok()) : reject(new TypeError('net'))
    })
    const { w, fn } = setup([() => response, ok])
    const ta = w.get('textarea')
    await ta.setValue('first')
    await w.get('form').trigger('submit')
    await ta.setValue('second')
    finish()
    await flushPromises()
    expect(ta.element.value).toBe('second')
    expect(w.get('button[type=submit]').text()).toBe('发送')
    await w.get('form').trigger('submit')
    await flushPromises()
    expect(bodyOf(fn, 1).body).toBe('second')
    expect(bodyOf(fn, 1).client_msg_id).not.toBe(bodyOf(fn, 0).client_msg_id)
  })

  it('离开页面再回来草稿还在，在途的发送不会变成两条', async () => {
    let fail!: () => void
    const lost = new Promise<Response>((_, reject) => (fail = () => reject(new TypeError('net'))))
    const first = setup([() => lost])
    await first.w.get('textarea').setValue('草稿')
    await first.w.get('form').trigger('submit')
    first.w.unmount()
    const { w, fn } = setup([ok])
    expect(w.get('textarea').element.value).toBe('草稿')
    fail()
    await w.get('form').trigger('submit')
    await flushPromises()
    expect(bodyOf(fn, 0).client_msg_id).toBe(bodyOf(first.fn, 0).client_msg_id)
    expect(w.get('textarea').element.value).toBe('')
    const other = mount(MessageComposer, { props: { instanceId: 'inst-2', name: '', hint: '', status: '' } })
    expect(other.get('textarea').element.value).toBe('')
  })

  it('超过上限不能发送', async () => {
    const { w } = setup([ok])
    await w.get('textarea').setValue('一二三四')
    expect(w.text()).toContain('上限')
    expect(w.get('button[type=submit]').attributes('disabled')).toBeDefined()
  })
})
