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
  const shown = await worker.evaluate(async (payload) => {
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
  }, {
    v: 1, kind: 'ask', instance_id: 'inst-abcdefghijkm', instance_name: '构建',
    body: '不得出现在锁屏的正文', url: 'https://irrelevant.invalid/',
  })
  expect(shown).toEqual({
    title: '构建 向你提问', body: '打开管理页查看。',
    data: { kind: 'ask', id: 'inst-abcdefghijkm' },
  })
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
