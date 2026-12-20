import { computed, shallowRef } from 'vue'

interface InstallPrompt extends Event {
  prompt(): Promise<{ outcome: 'accepted' | 'dismissed' }>
}

const installPrompt = shallowRef<InstallPrompt>()
const registration = shallowRef<ServiceWorkerRegistration>()
const waitingWorker = shallowRef<ServiceWorker>()
const registrationError = shallowRef<string>()
const displayMode = shallowRef(false)
let started = false
let switching = false

export const pwa = {
  canInstall: computed(() => !!installPrompt.value),
  installed: displayMode,
  registration,
  registrationError,
  updateReady: computed(() => !!waitingWorker.value),
  async install() {
    const event = installPrompt.value
    if (!event) return
    installPrompt.value = undefined
    await event.prompt()
  },
  update() {
    const worker = waitingWorker.value
    if (!worker || switching) return
    switching = true
    worker.postMessage('agent-os-update')
  },
}

export function startPwa() {
  if (started || typeof window === 'undefined') return
  started = true
  const standalone = window.matchMedia('(display-mode: standalone)')
  const syncDisplay = () => {
    displayMode.value = standalone.matches || !!(navigator as Navigator & { standalone?: boolean }).standalone
  }
  syncDisplay()
  standalone.addEventListener('change', syncDisplay)
  window.addEventListener('beforeinstallprompt', (event) => {
    event.preventDefault()
    installPrompt.value = event as InstallPrompt
  })
  window.addEventListener('appinstalled', () => {
    installPrompt.value = undefined
    syncDisplay()
  })
  if (!window.isSecureContext || !('serviceWorker' in navigator)) {
    registrationError.value = '需要浏览器信任的 HTTPS 或本机回环地址。'
    return
  }
  // 开发服务没有生产构建的静态清单。
  if (!import.meta.env.PROD) return
  navigator.serviceWorker.addEventListener('controllerchange', () => {
    if (switching) window.location.reload()
  })
  void navigator.serviceWorker.register('/sw.js', { scope: '/' }).then((reg) => {
    void navigator.serviceWorker.ready.then((active) => { registration.value = active })
    const noteWaiting = () => {
      waitingWorker.value = navigator.serviceWorker.controller ? reg.waiting ?? undefined : undefined
    }
    noteWaiting()
    reg.addEventListener('updatefound', () => reg.installing?.addEventListener('statechange', noteWaiting))
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') {
        noteWaiting()
        void reg.update().catch(() => { /* 离线时继续用旧版。 */ })
      }
    })
  }).catch(() => {
    registrationError.value = '浏览器未能注册 Service Worker，请检查证书和部署地址。'
  })
}
