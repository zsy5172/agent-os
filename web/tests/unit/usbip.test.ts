import { afterEach, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import NodeHardware from '@/components/NodeHardware.vue'

afterEach(() => vi.unstubAllGlobals())

const hardware = {
  node_id: 'node-1', online: true, reported: true, allow_usbip: true,
  devices: [], missing: [], added: [], gpio: [], i2c: [],
}
const offered = { items: [{ busid: '1-2.3', vendor: 0x0403, product: 0x6001 }] }

async function setup(list: () => Response | Promise<Response>) {
  const calls: { url: string; method?: string; body: unknown; signal?: AbortSignal | null }[] = []
  vi.stubGlobal('fetch', async (url: string, opts: RequestInit) => {
    calls.push({ url, method: opts.method, body: opts.body && JSON.parse(String(opts.body)), signal: opts.signal })
    if (url.endsWith('/hardware')) return Response.json(hardware)
    if (url.endsWith('/usbip/list')) return list()
    if (url.endsWith('/usbip')) return Response.json({ id: 'source1' })
    throw new Error(url)
  })
  const w = mount(NodeHardware, { props: { node: 'node-1' } })
  await flushPromises()
  await w.get('button').trigger('click')
  const host = w.get('input[placeholder*="192"]')
  const port = w.get('input[type="number"]')
  const bus = w.get('input[placeholder*="1-1"]')
  const load = w.get('form button[type="button"]')
  const add = w.get('button[type="submit"]')
  expect(load.attributes('disabled')).toBeDefined()
  await host.setValue('usb.example')
  expect(calls).toHaveLength(1)
  return { w, calls, host, port, bus, load, add }
}

it('仅点击按钮才列出设备，选择后提交地址、默认端口与总线号', async () => {
  const { w, calls, load, bus, add } = await setup(() => Response.json(offered))
  await load.trigger('click')
  await flushPromises()
  expect(calls[1]).toMatchObject({
    url: '/api/nodes/node-1/usbip/list', method: 'POST', body: { host: 'usb.example', port: 3240 },
  })
  expect(w.get('select').text()).toContain('1-2.3 · 0403:6001')
  expect(add.attributes('disabled')).toBeDefined()
  await w.get('select').setValue('1-2.3')
  expect((bus.element as HTMLInputElement).value).toBe('1-2.3')
  expect(add.attributes('disabled')).toBeUndefined()
  await w.get('form').trigger('submit')
  await flushPromises()
  expect(calls[2]).toMatchObject({
    url: '/api/nodes/node-1/usbip', method: 'POST', body: { host: 'usb.example', port: 3240, busid: '1-2.3' },
  })
  w.unmount()
})

it.each([false, true])('列表为空或节点不支持时仍可手动添加（旧节点 %s）', async (legacy) => {
  const { w, calls, port, bus, load } = await setup(() => legacy
    ? Response.json({ message: '节点不支持' }, { status: 404 })
    : Response.json({ items: [] }))
  await port.setValue('4000')
  await load.trigger('click')
  await flushPromises()
  expect(w.text()).toContain(legacy ? '节点不支持' : '未列出设备')
  expect(w.text()).toContain('可手动填写总线号')
  await bus.setValue('2-1')
  await w.get('form').trigger('submit')
  await flushPromises()
  expect(calls[2]?.body).toEqual({ host: 'usb.example', port: 4000, busid: '2-1' })
  w.unmount()
})

it('切换地址后忽略迟到的列表，修改端口清除已选设备', async () => {
  let finish!: (value: Response) => void
  const pending = new Promise<Response>(resolve => { finish = resolve })
  let first = true
  const { w, calls, host, port, load, add } = await setup(() => {
    if (!first) return Response.json(offered)
    first = false
    return pending
  })
  await load.trigger('click')
  await host.setValue('new.example')
  expect(calls[1]?.signal?.aborted).toBe(true)
  finish(Response.json(offered))
  await flushPromises()
  expect(w.find('select').exists()).toBe(false)
  await load.trigger('click')
  await flushPromises()
  await w.get('select').setValue('1-2.3')
  await port.setValue('4000')
  expect(add.attributes('disabled')).toBeDefined()
  expect(w.find('select').exists()).toBe(false)
  w.unmount()
})
