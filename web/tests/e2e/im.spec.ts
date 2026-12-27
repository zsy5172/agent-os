import { expect, test } from '@playwright/test'

test.use({ serviceWorkers: 'block' })

test('narrow admin can add an IM entry, bind chats and choose management operators without revealing credentials', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 840 })
  const posts: Record<string, unknown>[] = []
  const puts: Record<string, unknown>[] = []
  const actions: string[] = []
  let created = false
  let group: string | null = null
  let privateChat: string | null = null
  let permits: string[] = []
  let aliases: Record<string, string> = {}
  await page.route(/^https?:\/\/[^/]+\/api(?:\/|$)/, async route => {
    const req = route.request()
    const path = decodeURIComponent(new URL(req.url()).pathname)
    const method = req.method()
    const entry = {
      name: 'wc', adapter: 'wecom-bot', public_id: 'fake-bot', state: 'stopped', enabled: false,
      secret_set: true, secret_hint: 'MUST-NOT-RENDER', max_attachment_bytes: 104857600,
      last_error: null, last_outage: null, state_since: null,
    }
    let json: unknown = {}
    if (path === '/api/session') {
      json = { authenticated: true, username: 'admin', csrf_token: 'fake-csrf' }
    } else if (path === '/api/instances') {
      json = {
        items: [
          { id: 'plain', name: '构建实例', node_id: 'local', state: 'waiting', can_manage: false },
          { id: 'manager', name: '管理实例', node_id: 'local', state: 'waiting', can_manage: true },
        ],
        peer_pauses: [],
      }
    } else if (path === '/api/im/entries') {
      if (method === 'POST') { posts.push(req.postDataJSON()); created = true }
      json = method === 'POST' ? entry : { items: created ? [entry] : [] }
    } else if (path === '/api/im/entries/wc') {
      puts.push(req.postDataJSON())
      json = entry
    } else if (path === '/api/im/chats') {
      json = { items: created ? [
        { entry: 'wc', chat_key: 'g:build/team', kind: 'group', state: group ? 'bound' : 'unbound', instance_id: group, label: '研发群' },
        { entry: 'wc', chat_key: 'u:owner', kind: 'p2p', state: privateChat ? 'bound' : 'unbound', instance_id: privateChat, label: '管理员私聊' },
      ] : [] }
    } else if (path.endsWith('/binding')) {
      actions.push(method + ' ' + new URL(req.url()).pathname)
      const target = method === 'PUT' ? req.postDataJSON().instance_id : null
      if (path.includes('g:build/team')) group = target
      else privateChat = target
    } else if (path.endsWith('/operators')) {
      if (method === 'PUT') permits = req.postDataJSON().user_ids
      json = { items: permits.map(user_id => ({ user_id })) }
    } else if (path === '/api/im/names/wc') {
      if (method === 'PUT') aliases = req.postDataJSON().names
      json = { items: Object.entries(aliases).map(([user_id, name]) => ({ user_id, name })) }
    } else if (path === '/api/im/rejections') {
      json = { items: [{ route: 'wc:u:owner', user_id: 'operator-one', last_at: '2026-12-20T10:00:00Z', count: 1 }] }
    }
    await route.fulfill({ json })
  })

  await page.goto('/im')
  await expect(page.getByRole('heading', { name: '消息入口' })).toBeVisible()
  await page.getByRole('button', { name: '新建入口', exact: true }).click()
  const create = page.getByRole('form', { name: '入口配置' })
  await create.getByLabel('入口名').fill('wc')
  await create.getByLabel('平台').selectOption('wecom-bot')
  await create.getByLabel('Bot ID').fill('fake-bot')
  await create.getByLabel('密钥').fill('synthetic-write-only-secret')
  await create.getByRole('button', { name: '保存入口' }).click()
  await expect(page.getByText('密钥已设置', { exact: false })).toBeVisible()
  expect(posts).toEqual([{
    name: 'wc', adapter: 'wecom-bot', public_id: 'fake-bot', secret: 'synthetic-write-only-secret',
    max_attachment_bytes: 104857600, enabled: false,
  }])
  await expect(page.locator('body')).not.toContainText('MUST-NOT-RENDER')
  await page.getByRole('button', { name: '修改入口' }).click()
  await expect(create.getByLabel('密钥')).toHaveValue('')
  await create.getByLabel('启用入口').check()
  await create.getByRole('button', { name: '保存入口' }).click()
  await expect(create).toHaveCount(0)
  expect(puts).toHaveLength(1)
  expect(puts[0]).not.toHaveProperty('secret')
  expect(puts[0]).toMatchObject({ enabled: true })

  const groupRow = page.getByRole('listitem').filter({ has: page.getByText('研发群', { exact: true }) })
  await groupRow.getByRole('button', { name: '绑定', exact: true }).click()
  const binding = page.getByRole('form', { name: '会话绑定' })
  await expect(binding).toContainText('所有会话成员都能看到')
  await expect(binding).toContainText('收到的附件会存入实例工作区')
  await expect(binding.getByRole('option', { name: /管理实例/ })).toHaveCount(0)
  await binding.getByLabel('目标实例').selectOption('plain')
  await binding.getByRole('button', { name: '保存绑定' }).click()
  await expect(groupRow.getByRole('button', { name: '解除绑定' })).toBeVisible()
  expect(actions[0]).toBe('PUT /api/im/chats/wc/g%3Abuild%2Fteam/binding')

  const dm = page.getByRole('listitem').filter({ has: page.getByText('管理员私聊', { exact: true }) })
  await dm.getByRole('button', { name: '绑定', exact: true }).click()
  await binding.getByLabel('目标实例').selectOption('manager')
  await binding.getByRole('button', { name: '保存绑定' }).click()
  await dm.getByRole('button', { name: '指定管理人员' }).click()
  const manage = page.getByRole('form', { name: '管理人员' })
  await manage.getByRole('button', { name: '加入名单' }).click()
  await expect(manage.getByLabel(/平台用户 ID/)).toHaveValue('operator-one')
  expect(permits).toEqual([])
  await manage.getByRole('button', { name: '保存管理人员' }).click()
  await expect(manage).toHaveCount(0)
  expect(permits).toEqual(['operator-one'])

  await page.getByRole('button', { name: '发送人称呼' }).click()
  const names = page.getByRole('form', { name: '发送人称呼' })
  await names.getByRole('textbox').fill('operator-one 值班管理员')
  await names.getByRole('button', { name: '保存称呼' }).click()
  await expect(names).toHaveCount(0)
  expect(aliases).toEqual({ 'operator-one': '值班管理员' })

  page.once('dialog', dialog => dialog.accept())
  await groupRow.getByRole('button', { name: '解除绑定' }).click()
  await expect(groupRow.getByRole('button', { name: '绑定', exact: true })).toBeVisible()
  expect(actions).toContain('DELETE /api/im/chats/wc/g%3Abuild%2Fteam/binding')
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBeTruthy()
})
