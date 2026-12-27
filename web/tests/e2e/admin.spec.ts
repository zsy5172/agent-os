import { expect, test, type APIRequestContext, type Page } from '@playwright/test'

const USER = 'admin'
const PASS = 'secret123'

/** 记录内容安全策略违规与跨源请求，每个测试结束时检查。 */
function watch(page: Page, baseURL: string) {
  const problems: string[] = []
  page.on('console', (m) => {
    if (/Content Security Policy|Refused to/i.test(m.text())) problems.push(m.text())
  })
  page.on('pageerror', (e) => problems.push(`pageerror: ${e.message}`))
  page.on('request', (r) => {
    const u = r.url()
    if (!u.startsWith(baseURL) && !u.startsWith('data:')) problems.push(`external request: ${u}`)
  })
  return problems
}

async function login(page: Page) {
  await page.goto('/login')
  await page.getByLabel('用户名').fill(USER)
  await page.getByLabel('密码').fill(PASS)
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page).not.toHaveURL(/\/login/)
}

/** 带 CSRF 与 Origin 的接口请求，与页面共用 Cookie。 */
async function apiHeaders(request: APIRequestContext, baseURL: string) {
  const s = await (await request.get('/api/session')).json()
  return { 'X-CSRF-Token': s.csrf_token as string, Origin: baseURL }
}

test.describe.configure({ mode: 'serial' })

let instanceId = ''

test('登录失败与成功', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await page.goto('/')
  await expect(page).toHaveURL(/\/login/)
  await page.getByLabel('用户名').fill(USER)
  await page.getByLabel('密码').fill('wrong-password')
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page.getByRole('alert')).toContainText('用户名或密码错误')
  await page.getByLabel('密码').fill(PASS)
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page).not.toHaveURL(/\/login/)
  await expect(page.getByRole('button', { name: '退出', exact: true })).toBeVisible()
  expect(problems).toEqual([])
})

test('从网页端口转来：先登录，再回到原来的网址', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  const port = new URL(baseURL!).port
  // 用管理页自己的端口代替实例的网页。
  await page.goto(`/open?port=${port}&path=${encodeURIComponent('/nodes?from=open')}`)
  await expect(page).toHaveURL(/\/login/)
  await page.getByLabel('用户名').fill(USER)
  await page.getByLabel('密码').fill(PASS)
  await page.getByRole('button', { name: '登录' }).click()
  await expect(page).toHaveURL(`${baseURL}/nodes?from=open`)
  await page.goto('/open?port=0')
  await expect(page.getByRole('alert')).toContainText('缺少端口')
  expect(problems).toEqual([])
})

test('修改节点显示名，刷新后仍保留', async ({ page }) => {
  await login(page)
  await page.goto('/nodes')
  const row = page.getByRole('row').filter({ hasText: 'local' })
  await row.getByRole('button', { name: '改名' }).click()
  const dialog = page.getByRole('dialog', { name: '修改节点名称' })
  await dialog.getByLabel('节点名称').fill('验收工作站')
  await dialog.getByRole('button', { name: '保存' }).click()
  await expect(dialog).toBeHidden()
  await expect(row).toContainText('验收工作站')
  await page.reload()
  await expect(row).toContainText('验收工作站')
  await row.getByRole('button', { name: /验收工作站/ }).click()
  const details = page.getByRole('dialog', { name: '所属实例' })
  await expect(details).toContainText('验收工作站')
  await expect(details).toContainText('可用内存')
})

test('新建并启动实例，发消息后看到回复', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await login(page)
  await page.goto('/new')
  await page.getByLabel('显示名').fill('e2e')
  await page.getByLabel('简介').fill('端到端测试')
  await expect(page.getByLabel('创建后立即启用')).toBeChecked()
  await page.getByRole('button', { name: '创建', exact: true }).click()
  await expect(page).toHaveURL(/\/i\/inst-[a-z0-9]+$/)
  instanceId = page.url().split('/i/')[1]!

  const text = 'hello <b>bold</b> \u001b[31mred'
  await page.getByLabel('给 e2e 发消息').fill(text)
  await page.getByLabel('给 e2e 发消息').press('Control+Enter')
  const reply = page.locator('.bubble.agent').filter({ hasText: '收到：hello' })
  await expect(reply).toBeVisible()
  // HTML 与控制字符按文本显示
  await expect(page.locator('.bubble').filter({ hasText: '<b>bold</b>' }).first()).toBeVisible()
  await expect(page.locator('.bubble b')).toHaveCount(0)
  expect(problems).toEqual([])
})

test('语音通话按接听实例拨号，静音和断线后停止采集', async ({ page, context, baseURL }) => {
  await context.grantPermissions(['microphone'])
  const problems = watch(page, baseURL!)
  const controls: string[] = []
  let bytes = 0
  let closeUpstream: (() => void) | undefined
  await page.routeWebSocket('**/api/live', (ws) => {
    closeUpstream = () => { void ws.close() }
    ws.onMessage((raw) => {
      if (typeof raw !== 'string') {
        expect(raw.length).toBe(960)
        bytes += raw.length
        return
      }
      const msg = JSON.parse(raw)
      controls.push(msg.type)
      if (msg.type === 'start') {
        expect(msg.instance_id).toBe(instanceId)
        expect(msg.entry).toBe('instance')
        expect(msg.csrf).toBeTruthy()
        ws.send(JSON.stringify({ type: 'ready' }))
        ws.send(JSON.stringify({ type: 'caption', role: 'assistant', delta: '今天要做什么' }))
        ws.send(Buffer.alloc(960))
      }
    })
  })
  await login(page)
  await page.goto('/i/' + instanceId)
  const click = (name: string) => page.getByRole('button', { name, exact: true }).click()
  await click('语音通话')
  await click('开始通话')
  await expect(page.getByText('今天要做什么', { exact: false })).toBeVisible()
  await expect.poll(() => bytes).toBeGreaterThan(0)
  await click('静音')
  await expect.poll(() => controls).toContain('mute')
  const stopped = bytes
  await page.waitForTimeout(150)
  expect(bytes).toBe(stopped)
  await click('解除静音')
  await expect.poll(() => bytes).toBeGreaterThan(stopped)
  closeUpstream!()
  await expect(page.getByText('连接已断开，请重新拨打。')).toBeVisible()
  await click('开始通话')
  await expect(page.getByText('通话中', { exact: true })).toBeVisible()
  await click('挂断')
  await expect.poll(() => controls).toEqual(['start', 'mute', 'unmute', 'start', 'hangup'])
  expect(problems).toEqual([])
})

test('终端视图与 timeline 拼接一致', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await login(page)
  await page.goto(`/i/${instanceId}`)
  await page.getByRole('button', { name: '终端', exact: true }).click()
  const pre = page.getByTestId('terminal')
  await expect(pre).toContainText('收到：hello')
  const tl = await (await page.request.get(`/api/instances/${instanceId}/timeline?limit=200`)).json()
  let expected = ''
  for (const it of tl.items as { terminal: string }[]) expected += it.terminal
  if (!expected.endsWith('\n')) expected += '\n'
  expect(await pre.evaluate((el) => el.textContent)).toBe(expected)
  await page.getByRole('button', { name: '对话', exact: true }).click()
  expect(problems).toEqual([])
})

test('记忆条目新建、修改、冲突与删除', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await login(page)
  await page.setViewportSize({ width: 360, height: 740 })
  await page.goto(`/i/${instanceId}/memory`)
  await page.getByRole('button', { name: '新建条目' }).click()
  await page.getByLabel('名称').fill('Bad_Name')
  await expect(page.getByRole('button', { name: '创建', exact: true })).toBeDisabled()
  await page.getByLabel('名称').fill('e2e-note')
  await page.getByRole('button', { name: '创建', exact: true }).click()

  const editor = page.getByLabel('e2e-note.md 内容')
  await expect(editor).toBeVisible()
  await page.setViewportSize({ width: 1280, height: 800 })
  await editor.click()
  await page.keyboard.press('ControlOrMeta+End')
  await page.keyboard.type('第一版')
  // 延迟一次写入响应，保存期间继续键入的内容仍为未保存的草稿。
  let release!: () => void
  const hold = new Promise<void>(resolve => { release = resolve })
  await page.route(`**/api/instances/${instanceId}/memory/entries/e2e-note`, async route => {
    const response = await route.fetch()
    await hold
    await route.fulfill({ response })
  }, { times: 1 })
  const save = page.getByRole('button', { name: '保存', exact: true })
  await save.click()
  await editor.click()
  await page.keyboard.press('ControlOrMeta+End')
  await page.keyboard.type('新增草稿')
  release()
  await expect(page.getByRole('status').filter({ hasText: '已创建 e2e-note.md' })).toBeVisible()
  await expect(editor).toContainText('新增草稿')
  await expect(save).toBeEnabled()

  // 另一方通过接口改写文件
  const headers = await apiHeaders(page.request, baseURL!)
  const cur = await (await page.request.get(`/api/instances/${instanceId}/memory/entries/e2e-note`)).json()
  const put = await page.request.put(`/api/instances/${instanceId}/memory/entries/e2e-note`, {
    headers: { ...headers, 'If-Match': cur.sha256 },
    data: { content: `${cur.content}\n对方的修改\n` },
  })
  expect(put.ok()).toBe(true)

  await editor.click()
  await page.keyboard.press('ControlOrMeta+End')
  await page.keyboard.type('\n我的修改')
  await page.getByRole('button', { name: '保存', exact: true }).click()
  await expect(page.getByRole('alert').filter({ hasText: '文件在你打开后被修改过' })).toBeVisible()
  await expect(page.getByLabel('磁盘上的当前内容')).toContainText('对方的修改')
  await page.getByRole('button', { name: '保存合并结果' }).click()
  await expect(page.getByRole('status').filter({ hasText: '已保存 e2e-note.md' })).toBeVisible()
  const saved = await (await page.request.get(`/api/instances/${instanceId}/memory/entries/e2e-note`)).json()
  expect(saved.content).toContain('我的修改')

  await page.getByRole('button', { name: '删除条目' }).click()
  await page.getByRole('dialog', { name: '删除记忆条目' }).getByRole('button', { name: '删除' }).click()
  await expect(page.getByRole('status').filter({ hasText: '已删除 e2e-note.md' })).toBeVisible()
  expect(problems).toEqual([])
})

test('即时消息展示写入工作区的附件和平台投递失败原因', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await login(page)
  const api = `/api/instances/${instanceId}`
  const image = 'a'.repeat(64)
  const log = 'b'.repeat(64)
  await page.route(`**${api}/timeline?*`, route => route.fulfill({ json: {
    latest_seq: 2, has_more: false, items: [
      { seq: 1, type: 'message.in', source: 'mock', from: '测试', message_id: 'm1', at: '2026-12-21T10:00:00Z',
        body: '文件', attachments: [
          { idx: 1, digest: image, name: 'logo.png', state: 'written', kind: '图片', mime: 'image/png' },
          { idx: 2, digest: log, name: 'build.log', state: 'written', kind: '文件', mime: 'text/plain' },
        ] },
      { seq: 2, type: 'message.out', kind: 'reply', body: '回复', status: 'failed',
        at: '2026-12-21T10:00:01Z', error_code: '230002' },
    ],
  } }))
  await page.route(`**${api}/attachments/${image}`, route => route.fulfill({
    contentType: 'image/png', body: Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=', 'base64'),
  }))
  await page.goto(`/i/${instanceId}`)
  await expect(page.getByRole('img', { name: 'logo.png' })).toHaveAttribute('src', `${api}/attachments/${image}`)
  await expect(page.getByRole('link', { name: /build\.log/ })).toHaveAttribute('href', `${api}/attachments/${log}`)
  await expect(page.getByText('发送失败：平台错误码 230002')).toBeVisible()
  expect(problems).toEqual([])
})

test('停止与归档需要确认', async ({ page, baseURL }) => {
  const problems = watch(page, baseURL!)
  await login(page)
  await page.goto(`/i/${instanceId}/overview`)
  await page.getByRole('button', { name: '停止', exact: true }).click()
  await expect(page.locator('header').getByText('已停止')).toBeVisible()

  await page.getByRole('button', { name: '更多 ▾' }).click()
  await page.getByRole('menuitem', { name: '归档…' }).click()
  const dialog = page.getByRole('dialog', { name: '归档实例' })
  const confirm = dialog.getByRole('button', { name: '归档', exact: true })
  await expect(confirm).toBeDisabled()
  await dialog.getByLabel(/输入实例显示名/).fill('e2e')
  await confirm.click()

  await expect
    .poll(async () => (await (await page.request.get(`/api/instances/${instanceId}`)).json()).archived)
    .toBe(true)
  await page.goto('/archived')
  await expect(page.getByRole('cell', { name: /e2e/ })).toBeVisible()
  expect(problems).toEqual([])
})
