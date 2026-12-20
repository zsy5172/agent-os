// 端到端测试：启动带 embed-web 的 agent-os（driver = "sim"，sim_echo = true），用 Chromium 走管理页的主要路径。
// 先运行 scripts/build-web.sh 和 `cargo build --features embed-web`；可用 AGENT_OS_BIN 指定二进制。
import { defineConfig, devices } from '@playwright/test'

const port = Number(process.env.AGENT_OS_E2E_PORT ?? 7712)
const baseURL = `http://127.0.0.1:${port}`

export default defineConfig({
  testDir: 'tests/e2e',
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  timeout: 60_000,
  expect: { timeout: 15_000 },
  reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : 'list',
  use: {
    baseURL,
    locale: 'zh-CN',
    trace: 'retain-on-failure',
  },
  projects: [{ name: 'chromium', use: {
    ...devices['Desktop Chrome'],
    launchOptions: { executablePath: process.env.AGENT_OS_E2E_CHROMIUM, args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream'] },
  } }],
  webServer: {
    command: `bash tests/e2e/serve.sh ${port}`,
    url: `${baseURL}/api/session`,
    reuseExistingServer: false,
    timeout: 60_000,
    stdout: 'pipe',
    stderr: 'pipe',
  },
})
