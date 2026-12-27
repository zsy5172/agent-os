import { defineStore } from 'pinia'
import { ref } from 'vue'
import { api } from '@/api'
import { setCsrfToken } from '@/api/client'
import type { SessionInfo } from '@/api/types'
import { clearDrafts } from '@/lib/drafts'

export const useSession = defineStore('session', () => {
  const info = ref<SessionInfo | null>(null)

  function apply(s: SessionInfo) {
    info.value = s
    setCsrfToken(s.authenticated ? s.csrf_token : null)
  }

  async function load(): Promise<SessionInfo> {
    const s = await api.session()
    apply(s)
    return s
  }

  async function login(username: string, password: string): Promise<void> {
    apply(await api.login(username, password))
  }

  async function logout(pushDevice?: string | null): Promise<void> {
    try {
      await api.logout(pushDevice)
    } finally {
      clearDrafts()
      clear()
    }
  }

  function clear() {
    if (info.value) apply({ ...info.value, authenticated: false, csrf_token: undefined })
    else setCsrfToken(null)
  }

  return { info, load, login, logout, clear }
})
