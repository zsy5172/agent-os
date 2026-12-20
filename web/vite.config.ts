import { fileURLToPath, URL } from 'node:url'
import { createHash } from 'node:crypto'
import { readFileSync, readdirSync } from 'node:fs'
import { defineConfig, type Plugin } from 'vite'
import vue from '@vitejs/plugin-vue'

// 开发时把 /api 代理到本机的 agent-os（16）。
const target = process.env.AGENT_OS_URL ?? 'http://127.0.0.1:7700'

function appShell(): Plugin {
  return {
    name: 'agent-os-app-shell',
    apply: 'build',
    generateBundle: {
      order: 'post',
      handler(_options, bundle) {
        const root = new URL('./public/', import.meta.url)
        const publicFiles = ['manifest.webmanifest', 'microphone.js',
          ...readdirSync(new URL('icons/', root)).sort().map((name) => 'icons/' + name)]
        const source = readFileSync(new URL('./sw.js.in', import.meta.url), 'utf8')
        const hash = createHash('sha256').update(source)
        const files = ['/index.html']
        for (const f of publicFiles) {
          hash.update(readFileSync(new URL(f, root)))
          files.push('/' + f)
        }
        for (const name of Object.keys(bundle).sort()) {
          const asset = bundle[name]
          hash.update(asset.type === 'asset' ? asset.source : asset.code)
          if (name.startsWith('assets/')) files.push('/' + name)
        }
        this.emitFile({
          type: 'asset',
          fileName: 'sw.js',
          source: source.replace('__BUILD_ID__', JSON.stringify(hash.digest('hex').slice(0, 16)))
            .replace('__APP_SHELL__', JSON.stringify(files)),
        })
      },
    },
  }
}

export default defineConfig({
  plugins: [vue(), appShell()],
  resolve: { alias: { '@': fileURLToPath(new URL('./src', import.meta.url)) } },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    // 产物只含同源脚本与样式，不内联任何资源，满足内容安全策略。
    assetsInlineLimit: 0,
    modulePreload: { polyfill: false },
    chunkSizeWarningLimit: 1500,
  },
  server: {
    proxy: {
      // 后端校验 Host 与 Origin，开发时改写成目标地址。
      '/api': {
        target,
        changeOrigin: true,
        ws: true,
        configure: (proxy) => {
          proxy.on('proxyReqWs', (req) => {
            if (req.getHeader('origin')) req.setHeader('origin', target)
          })
          proxy.on('proxyReq', (req) => {
            if (req.getHeader('origin')) req.setHeader('origin', target)
          })
        },
      },
    },
  },
})
