import { afterEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import InstancePages from '@/components/InstancePages.vue'
import { api } from '@/api'
import type { InstancePort } from '@/api/types'
import { mayOpen, openTarget, pageUrl } from '@/lib/pages'

const at = { protocol: 'https:', hostname: 'main.lan' }

describe('网页网址', () => {
  it('跟着打开管理页用的主机走', () => {
    expect(pageUrl(7800, '/', at)).toBe('https://main.lan:7800/')
    expect(pageUrl(7801, '/a?b=1', { protocol: 'http:', hostname: '[fd00::2]' })).toBe('http://[fd00::2]:7801/a?b=1')
  })

  it('/open 只会去同主机的端口', () => {
    expect(openTarget({ port: '7800', path: '/a?b=1#c' }, at)).toBe('https://main.lan:7800/a?b=1#c')
    expect(openTarget({ port: '7800' }, at)).toBe('https://main.lan:7800/')
    for (const path of ['//evil.example/x', '/\\evil.example', '@evil.example', 'https://evil.example']) {
      expect(new URL(openTarget({ port: '7800', path }, at)!).host).toBe('main.lan:7800')
    }
    for (const port of [undefined, '', '0', '65536', '-1', '80@evil.example', '7800.5', ['7800']]) {
      expect(openTarget({ port }, at)).toBeNull()
    }
  })

  it('几秒内又转回来时停下', () => {
    sessionStorage.clear()
    expect(mayOpen('https://main.lan:7800/', 1000)).toBe(true)
    expect(mayOpen('https://main.lan:7801/', 1500)).toBe(true)
    expect(mayOpen('https://main.lan:7801/', 2000)).toBe(false)
    expect(mayOpen('https://main.lan:7801/', 9000)).toBe(true)
  })
})

describe('概览里的网页', () => {
  afterEach(() => vi.restoreAllMocks())
  const port = (p: Partial<InstancePort>): InstancePort => ({
    port: 7800,
    target: 3000,
    name: '看板',
    created_at: '2026-12-26T00:00:00Z',
    url: 'http://192.0.2.1:7800/',
    listening: true,
    ...p,
  })

  it('列出网址，确认后收回', async () => {
    const w = mount(InstancePages, {
      props: { instance: 'a', ports: [port({}), port({ port: 7801, target: 80, name: '', listening: false })] },
    })
    expect(w.findAll('a').map((a) => a.attributes('href'))).toEqual([pageUrl(7800), pageUrl(7801)])
    expect(w.text()).toContain('没有监听')

    const close = vi.spyOn(api, 'closePort').mockResolvedValue({})
    const ask = vi.spyOn(window, 'confirm').mockReturnValue(false)
    await w.findAll('button')[0]!.trigger('click')
    expect(close).not.toHaveBeenCalled()
    ask.mockReturnValue(true)
    await w.findAll('button')[0]!.trigger('click')
    await flushPromises()
    expect(close).toHaveBeenCalledWith('a', 3000)
    expect(w.emitted('changed')).toHaveLength(1)
  })
})
