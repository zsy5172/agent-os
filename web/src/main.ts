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

createApp(App).use(createPinia()).use(router).mount('#app')
