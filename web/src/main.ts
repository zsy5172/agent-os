import { createApp } from 'vue'
import { createPinia } from 'pinia'
import App from './App.vue'
import { router } from './router'
import { applyTheme, watchSystemTheme } from './lib/theme'
import './styles/main.css'

applyTheme()
watchSystemTheme()

createApp(App).use(createPinia()).use(router).mount('#app')
