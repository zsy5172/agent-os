import { expect, test } from '@playwright/test'

test('安装清单、离线外壳与私有接口的缓存隔离', async ({ page, request, context }) => {
  const manifest = await request.get('/manifest.webmanifest')
  expect(manifest.headers()['content-type']).toContain('application/manifest+json')
  expect(await manifest.json()).toMatchObject({ id: '/', display: 'standalone', start_url: '/' })
  const sw = await request.get('/sw.js')
  expect(sw.headers()['cache-control']).toBe('no-cache')
  expect(sw.headers()['content-security-policy']).toContain("worker-src 'self'")
  expect(sw.headers()['content-security-policy']).toContain("manifest-src 'self'")
  expect((await request.get('/icons/absent.png')).status()).toBe(404)

  await page.goto('/')
  await page.evaluate(() => navigator.serviceWorker.ready.then(() => true))
  await expect.poll(() => page.evaluate(() => !!navigator.serviceWorker.controller)).toBeTruthy()
  await page.getByLabel('用户名').fill('admin')
  await page.getByLabel('密码').fill('secret123')
  await page.getByRole('button', { name: '登录' }).click()
  await page.getByRole('link', { name: '安装与通知' }).click()
  await expect(page.getByRole('heading', { name: '安装与通知' })).toBeVisible()

  const keys = await page.evaluate(async () => {
    const names = await caches.keys()
    if (names.length !== 1) return []
    return (await (await caches.open(names[0])).keys()).map((entry) => new URL(entry.url).pathname)
  })
  expect(keys).toContain('/index.html')
  expect(keys).toContain('/manifest.webmanifest')
  expect(keys.length).toBeGreaterThan(10)
  expect(keys.every((key) => !key.startsWith('/api') && !key.startsWith('/node'))).toBeTruthy()
  expect(await page.evaluate(() => indexedDB.databases())).toEqual([])

  await context.setOffline(true)
  await page.reload()
  await expect(page.getByText(/连不上 Main/)).toBeVisible()
  await expect(page.getByRole('button', { name: '重试连接' })).toBeVisible()
  expect(await page.evaluate(() => fetch('/api/session').then(() => true, () => false))).toBeFalsy()
})

test('合成 Push 事件交给浏览器的内容仅是通知摘要', async ({ page, context }) => {
  const workerFound = context.waitForEvent('serviceworker')
  await page.goto('/')
  await page.evaluate(() => navigator.serviceWorker.ready.then(() => true))
  const worker = await workerFound
  // Chromium headless 尚无设备通知中心；在真实 worker 中注入事件并替换
  // showNotification，核对传给浏览器的参数，不声称设备收到。
  const show = (payload: unknown) => worker.evaluate(async (payload) => {
    // The project TS libs describe pages, not the service worker realm.
    const registration = (self as unknown as { registration: ServiceWorkerRegistration }).registration
    const original = registration.showNotification
    let result: { title: string; body?: string; data: unknown } | undefined
    registration.showNotification = async (title, options) => {
      result = { title, body: options?.body, data: options?.data }
    }
    try {
      await new Promise<void>((resolve, reject) => {
        const event = Object.assign(new Event('push'), {
          data: { json: () => payload },
          waitUntil: (p: Promise<void>) => { void p.then(resolve, reject) },
        })
        self.dispatchEvent(event)
      })
      return result
    } finally {
      registration.showNotification = original
    }
  }, payload)
  const id = 'inst-abcdefghijkm'
  expect(await show({
    v: 1, kind: 'ask', instance_id: id, instance_name: '构建',
    body: '不得出现在锁屏的正文', url: 'https://irrelevant.invalid/',
  })).toEqual({ title: '构建 向你提问', body: '打开管理页查看。', data: { kind: 'ask', id } })
  expect(await show({ v: 1, kind: 'reply', instance_id: id, instance_name: '构建', count: 3 }))
    .toEqual({ title: '构建 有 3 条新回复', body: '有 3 条提醒，打开查看。', data: { kind: 'reply', id } })
  // detail = "none"：不带实例名。
  expect(await show({ v: 1, kind: 'ask', instance_id: id }))
    .toEqual({ title: 'Agent OS 有新通知', body: '打开管理页查看。', data: { kind: 'ask', id } })
  // 一小时超过 30 条后的汇总。
  expect(await show({ v: 1, kind: 'summary', instance_id: null, count: 12 }))
    .toEqual({ title: 'Agent OS 有新通知', body: '还有 12 条通知，打开查看。', data: { kind: 'summary', id: '' } })
})

test('360px 管理页：顶栏菜单、窄屏节点卡片和记忆编辑返回', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 720 })
  await page.goto('/login')
  await page.getByLabel('用户名').fill('admin')
  await page.getByLabel('密码').fill('secret123')
  await page.getByRole('button', { name: '登录' }).click()
  await page.locator('summary[aria-label="管理页选项"]').click()
  await expect(page.locator('.device-options').getByRole('link', { name: '安装与通知' })).toBeVisible()

  await page.goto('/nodes')
  await expect(page.locator('table[data-mobile="cards"] td[data-label="节点"]').first()).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(360)

  await page.goto('/new')
  await page.getByLabel('显示名').fill('mobile-pwa')
  await page.getByRole('button', { name: '创建', exact: true }).click()
  await expect(page).toHaveURL(/\/i\/inst-[a-z0-9]+$/)
  await page.getByRole('link', { name: '记忆', exact: true }).click()
  await page.getByRole('button', { name: /AGENTS\.md/ }).click()
  await expect(page.getByRole('button', { name: '返回记忆文件' })).toBeVisible()
  await expect(page.locator('aside[aria-label="记忆文件"]')).toBeHidden()
  await page.getByRole('button', { name: '返回记忆文件' }).click()
  await expect(page.getByRole('button', { name: /AGENTS\.md/ })).toBeVisible()
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(360)
})

test('已授权设备在重新登录后静默续订，不再次请求权限', async ({ page, context }) => {
  await context.grantPermissions(['notifications'])
  const authorizedAppKey = 'AQID'
  await page.addInitScript(() => {
    localStorage.setItem('agent-os-push-device', 'old-device')
    const fake = {
      getSubscription: async () => null,
      subscribe: async () => ({
        endpoint: 'https://fcm.googleapis.com/synthetic-device-not-sent',
        toJSON: () => ({
          endpoint: 'https://fcm.googleapis.com/synthetic-device-not-sent',
          keys: { p256dh: 'dummy', auth: 'dummy' },
        }),
      }),
    }
    if (!('PushManager' in window)) Object.defineProperty(window, 'PushManager', { value: function PushManager() {} })
    Object.defineProperty(ServiceWorkerRegistration.prototype, 'pushManager', { get: () => fake })
    Object.defineProperty(Notification, 'permission', { get: () => 'granted' })
    Notification.requestPermission = async () => { throw new Error('续订不应再请求权限') }
  })
  let renewed: Record<string, unknown> | undefined
  await page.route(/\/api\/push(?:\/subscriptions)?$/, async (route) => {
    if (route.request().method() === 'POST') {
      expect(new URL(route.request().url()).pathname).toBe('/api/push/subscriptions')
      expect(route.request().headers()['x-csrf-token']).toBeTruthy()
      renewed = route.request().postDataJSON()
      await route.fulfill({ json: { id: 'renewed-device' } })
    } else await route.fulfill({ json: {
      enabled: true, public_key: authorizedAppKey,
      devices: [{ id: 'old-device', name: '测试手机', events: ['ask'], needs_renewal: true }],
      events: ['reply', 'ask', 'progress'],
    } })
  })
  await page.goto('/login')
  await page.getByLabel('用户名').fill('admin')
  await page.getByLabel('密码').fill('secret123')
  await page.getByRole('button', { name: '登录' }).click()
  await page.bringToFront()
  await expect.poll(() => renewed).toMatchObject({
    previous_id: 'old-device',
    application_server_key: authorizedAppKey,
    name: '测试手机', events: ['ask'],
  })
  await expect.poll(() => page.evaluate(() => localStorage.getItem('agent-os-push-device')))
    .toBe('renewed-device')
})

test('首次加载实例列表时清除已恢复的应用角标', async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'setAppBadge', { value: async (count: number) => {
      document.documentElement.dataset.badge = String(count)
    } })
  })
  await page.route('**/api/instances', async (route) => {
    const response = await route.fetch()
    await route.fulfill({ response, json: { ...await response.json(), items: [] } })
  })
  await page.goto('/login')
  await page.getByLabel('用户名').fill('admin')
  await page.getByLabel('密码').fill('secret123')
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page.locator('html')).toHaveAttribute('data-badge', '0')
})
