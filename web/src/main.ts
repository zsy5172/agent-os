import { createApp } from 'vue'
import { createPinia } from 'pinia'
import App from './App.vue'
import { router } from './router'
import { applyTheme, watchSystemTheme } from './lib/theme'
import { startPwa } from './lib/pwa'
import './styles/main.css'

applyTheme()
watchSystemTheme()
startPwa()

// iOS 未实现 interactive-widget=resizes-content；软键盘显示时按可见高度布局。
const viewport = window.visualViewport
const ios = /iPhone|iPad|iPod/.test(navigator.userAgent)
  || (/Mac/.test(navigator.userAgent) && navigator.maxTouchPoints > 1)
if (ios && viewport) {
  const fit = () => {
    const root = document.documentElement
    if (Math.abs(viewport.scale - 1) < 0.02 && window.innerHeight - viewport.height > 100) {
      root.style.setProperty('--keyboard-height', Math.round(viewport.height) + 'px')
    } else root.style.removeProperty('--keyboard-height')
  }
  viewport.addEventListener('resize', fit)
  window.addEventListener('orientationchange', fit)
  fit()
}

createApp(App).use(createPinia()).use(router).mount('#app')
