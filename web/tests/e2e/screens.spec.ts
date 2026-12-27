// A103：四种屏幕尺寸逐页检查。窄屏和触屏的可点击元素不小于 44×44，所有尺寸没有横向溢出，
// 键盘能走到每个可点击元素。做法见 docs/implementation/admin-pwa.md。
import { expect, test, type APIRequestContext, type BrowserContext, type Page } from '@playwright/test'

const LONG = '一个名字很长的实例-with-an-unbroken-latin-tail-0123456789'
const SIZES = [
  { name: '360×740', width: 360, height: 740, touch: true },
  { name: '390×844', width: 390, height: 844, touch: true },
  { name: '768×1024', width: 768, height: 1024, touch: true },
  { name: '1280×800', width: 1280, height: 800, touch: false },
]

async function login(page: Page) {
  await page.goto('/login')
  await page.getByLabel('用户名').fill('admin')
  await page.getByLabel('密码').fill('secret123')
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page).not.toHaveURL(/\/login/)
}

async function headers(request: APIRequestContext, baseURL: string) {
  const s = await (await request.get('/api/session')).json()
  return { 'X-CSRF-Token': s.csrf_token as string, Origin: baseURL }
}

/** 页面里不合要求的地方，每项一行。 */
async function problems(page: Page, touch: boolean): Promise<string[]> {
  return page.evaluate((touch) => {
    const out: string[] = []
    const width = document.documentElement.clientWidth
    const label = (el: Element) => {
      const text = (el.getAttribute('aria-label') || el.textContent || (el as HTMLInputElement).placeholder || '').trim()
      return `<${el.tagName.toLowerCase()} class="${el.getAttribute('class') ?? ''}"> ${text.slice(0, 30)}`
    }
    if (document.documentElement.scrollWidth > width) {
      out.push(`页面横向溢出 ${document.documentElement.scrollWidth} > ${width}`)
    }
    // 自己能横向滚动的容器（代码块、标签页）里的内容可以更宽。
    const scrolls = (el: Element | null): boolean => {
      for (let p = el?.parentElement; p; p = p.parentElement) {
        if (/auto|scroll|hidden|clip/.test(getComputedStyle(p).overflowX) && p.clientWidth <= width) {
          const s = getComputedStyle(p).overflowX
          if (/auto|scroll/.test(s) && !p.matches('.page, main, .content')) return true
        }
      }
      return false
    }
    const visible = (el: Element) => {
      const r = el.getBoundingClientRect()
      const s = getComputedStyle(el)
      return r.width > 0 && r.height > 0 && s.visibility === 'visible' && s.opacity !== '0'
        && (el as HTMLElement).checkVisibility?.() !== false
    }
    for (const el of document.querySelectorAll('body *')) {
      const r = el.getBoundingClientRect()
      if (visible(el) && r.right > width + 1 && !scrolls(el)) out.push(`超出右边 ${Math.round(r.right)}：${label(el)}`)
    }
    if (!touch) return out
    const targets = 'button, a[href], summary, select, input, textarea, [role="button"], [role="tab"], tr.clickable'
    for (const el of document.querySelectorAll(targets)) {
      if (!visible(el) || el.closest('.cm-editor, [aria-hidden="true"], [inert]')) continue
      // 正文里的链接随文字排（WCAG 2.5.8 的例外）。
      if (el.matches('a') && el.closest('p, .markdown, .hint, li:not(.nav-item)') && getComputedStyle(el).display === 'inline') continue
      // 勾选框连同它的文字一起点。
      const box = (el.matches('input[type="checkbox"], input[type="radio"]') ? el.closest('label') ?? el : el).getBoundingClientRect()
      if (box.width < 43.5 || box.height < 43.5) {
        out.push(`太小 ${Math.round(box.width)}×${Math.round(box.height)}：${label(el)}`)
      }
    }
    return [...new Set(out)]
  }, touch)
}

let instance = ''
let archived = ''

test.beforeAll(async ({ browser, baseURL }) => {
  const context = await browser.newContext({ baseURL })
  const page = await context.newPage()
  await login(page)
  const h = await headers(context.request, baseURL!)
  const create = async (name: string) => {
    await page.goto('/new')
    await page.getByLabel('显示名').fill(name)
    await page.getByRole('button', { name: '创建', exact: true }).click()
    await expect(page).toHaveURL(/\/i\/inst-[a-z0-9]+$/)
    return page.url().split('/i/')[1]!
  }
  archived = await create('已归档的实例')
  instance = await create(LONG)
  await page.getByLabel(new RegExp(`给 .*发消息`)).fill('第一行\n```\n' + 'x'.repeat(300) + '\n```\n' + 'https://example.test/' + 'path/'.repeat(40))
  await page.getByRole('button', { name: '发送' }).click()
  await expect(page.locator('.bubble').nth(1)).toBeVisible()
  const op = await context.request.post(`/api/instances/${archived}/operations`, {
    headers: { ...h, 'Idempotency-Key': `screens-${Date.now()}` },
    data: { kind: 'archive', confirm_name: '已归档的实例', confirm: true },
  })
  expect(op.ok(), await op.text()).toBeTruthy()
  await context.close()
})

const PAGES: [string, () => string, string][] = [
  ['总览', () => '/', 'main'],
  ['新建实例', () => '/new', 'form'],
  ['通知', () => '/notifications', 'h1'],
  ['账号', () => '/accounts', 'h1'],
  ['节点', () => '/nodes', 'table'],
  ['即时消息', () => '/im', 'h1'],
  ['审计', () => '/audit', 'table'],
  ['已归档', () => '/archived', 'table'],
  ['会话', () => `/i/${instance}`, '.bubble'],
  ['概览', () => `/i/${instance}/overview`, '.card'],
  ['作业', () => `/i/${instance}/jobs`, 'main'],
  ['记忆', () => `/i/${instance}/memory`, 'main'],
  ['设置', () => `/i/${instance}/settings`, '.settings .card'],
]

for (const size of SIZES) {
  test(`${size.name}：逐页没有横向溢出，可点击元素够大`, async ({ browser, baseURL }) => {
    const context = await browser.newContext({
      baseURL, locale: 'zh-CN', viewport: { width: size.width, height: size.height }, hasTouch: size.touch, isMobile: size.touch,
    })
    const page = await context.newPage()
    await page.goto('/login')
    expect.soft(await problems(page, size.touch), '登录').toEqual([])
    await login(page)
    for (const [name, path, ready] of PAGES) {
      await page.goto(path())
      await expect(page.locator(ready).first(), name).toBeVisible()
      await page.waitForTimeout(300)
      expect.soft(await problems(page, size.touch), name).toEqual([])
    }
    await context.close()
  })
}

test('360×740：表格是卡片，记忆分两屏，对话框和作业输出占满屏幕', async ({ browser, baseURL }) => {
  const context = await browser.newContext({
    baseURL, locale: 'zh-CN', viewport: { width: 360, height: 740 }, hasTouch: true, isMobile: true,
  })
  const page = await context.newPage()
  await login(page)
  for (const path of ['/nodes', '/audit', '/archived']) {
    await page.goto(path)
    const row = page.locator('table[data-mobile="cards"] tbody tr').first()
    await expect(row).toBeVisible()
    expect(await row.evaluate((el) => getComputedStyle(el).display), path).toBe('block')
    await expect(row.locator('td').first()).toHaveAttribute('data-label', /.+/)
  }

  await page.goto(`/i/${instance}/memory`)
  await page.getByRole('button', { name: /AGENTS\.md/ }).click()
  await expect(page.locator('aside[aria-label="记忆文件"]')).toBeHidden()
  expect.soft(await problems(page, true), '记忆编辑器').toEqual([])

  const full = async (selector: string) => {
    const box = (await page.locator(selector).boundingBox())!
    expect(box, selector).toMatchObject({ x: 0, width: 360 })
    return box
  }
  await page.goto(`/i/${instance}`)
  await page.getByRole('button', { name: '更多 ▾' }).click()
  await expect(page.getByRole('menu')).toBeVisible()
  expect.soft(await problems(page, true), '更多菜单').toEqual([])
  await page.getByRole('menuitem', { name: '归档…' }).click()
  expect((await full('dialog[open]')).height).toBe(740)
  expect.soft(await problems(page, true), '对话框').toEqual([])
  await page.keyboard.press('Escape')
  await expect(page.locator('dialog[open]')).toHaveCount(0)

  // 模拟驱动没有后台作业，用合成的回应代替。
  const job = {
    job_id: 'j7', epoch: 1, command: 'make ' + 'x'.repeat(200), state: 'done', started_at: '2026-01-02T03:04:05Z',
    ended_at: '2026-01-02T03:05:05Z', exit_code: 0, signal: null, restarts: 0, cancelled_by_admin: false,
  }
  await page.route(`**/api/instances/${instance}/jobs`, (r) => r.fulfill({ json: { items: [job] } }))
  await page.route(`**/api/instances/${instance}/jobs/j7/output**`, (r) => r.fulfill({ json: {
    job, blocks: [{ block: 3, stream: 'stdout', data: '输出 ' + 'y'.repeat(400) + '\n' }], gaps: [{ from: 1, to: 2 }],
  } }))
  await page.goto(`/i/${instance}/jobs`)
  await page.getByText('j7', { exact: true }).click()
  await expect(page.getByText('有 1 段输出未保存')).toBeVisible()
  await full('aside[aria-label="作业输出"]')
  await expect(page.locator('.jobs .list')).toBeHidden()
  expect.soft(await problems(page, true), '作业输出').toEqual([])
  await page.getByRole('button', { name: '返回作业列表' }).click()
  await expect(page.locator('.jobs .list')).toBeVisible()
  await context.close()
})

test('1280×800：只用键盘走到每个可点击元素，打开和关闭对话框', async ({ browser, baseURL }) => {
  const context = await browser.newContext({ baseURL, locale: 'zh-CN', viewport: { width: 1280, height: 800 } })
  const page = await context.newPage()
  await login(page)
  for (const [name, path, ready] of PAGES) {
    await page.goto(path())
    await expect(page.locator(ready).first(), name).toBeVisible()
    await page.waitForTimeout(300)
    // 编辑器里 Tab 用来缩进，跳过它内部；其余可点击元素都要在 Tab 顺序里。
    const missed = await page.evaluate(() => {
      const targets = 'button, a[href], summary, select, input, textarea, [role="button"], tr.clickable'
      return [...document.querySelectorAll<HTMLElement>(targets)]
        .filter((el) => el.checkVisibility() && !el.closest('.cm-editor, [inert]') && !(el as HTMLButtonElement).disabled)
        .filter((el) => el.tabIndex < 0)
        .map((el) => el.outerHTML.slice(0, 80))
    })
    expect.soft(missed, name).toEqual([])
  }

  await page.goto(`/i/${instance}`)
  await expect(page.locator('.bubble').first()).toBeVisible()
  const focused = () => page.evaluate(() => (document.activeElement?.textContent ?? '').trim())
  const tabTo = async (text: string) => {
    for (let i = 0; i < 40 && (await focused()) !== text; i++) await page.keyboard.press('Tab')
    expect(await focused()).toBe(text)
  }
  await tabTo('更多 ▾')
  await page.keyboard.press('Enter')
  await expect(page.getByRole('menu')).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(page.getByRole('menu')).toHaveCount(0)
  await page.keyboard.press('Enter')
  await tabTo('归档…')
  await page.keyboard.press('Enter')
  await expect(page.locator('dialog[open]')).toBeVisible()
  for (let i = 0; i < 12; i++) {
    await page.keyboard.press('Tab')
    expect(await page.evaluate(() => document.activeElement === document.body || !!document.activeElement?.closest('dialog'))).toBe(true)
  }
  await page.keyboard.press('Escape')
  await expect(page.locator('dialog[open]')).toHaveCount(0)
  expect(await focused()).toBe('更多 ▾')
  await context.close()
})
