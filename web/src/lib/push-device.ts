import { shallowRef } from 'vue'
import { request } from '@/api/client'
import { pwa } from './pwa'

const storage = 'agent-os-push-device'
export interface Device {
  id: string
  name: string
  events: string[]
  endpoint_host: string
  created_at: string
  last_accepted_at?: string
  last_error?: string
  needs_renewal?: boolean
}
export interface PushInfo {
  enabled: boolean
  reason?: string
  public_key?: string
  devices?: Device[]
  events?: string[]
}

function knownId(): string | null {
  try { return localStorage.getItem(storage) } catch { return null }
}
export const pushDevice = shallowRef(knownId())
export const renewalNeeded = shallowRef(false)
let resyncing = false

export function deviceId(id: string | null) {
  pushDevice.value = id
  renewalNeeded.value = false
  try {
    if (id) localStorage.setItem(storage, id)
    else localStorage.removeItem(storage)
  } catch { /* 存储禁用时，内存仍能记录本页设备。 */ }
}

function keyBytes(base64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(base64.replace(/-/g, '+').replace(/_/g, '/'))
  return Uint8Array.from(binary, (c) => c.charCodeAt(0))
}

function matches(subscription: PushSubscription, expected: Uint8Array): boolean {
  const old = new Uint8Array(subscription.options.applicationServerKey ?? new ArrayBuffer(0))
  return old.length === expected.length && old.every((v, i) => v === expected[i])
}

async function endpointId(sub: PushSubscription): Promise<string> {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(sub.endpoint))
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, '0')).join('')
}

export async function browserSubscription(reg: ServiceWorkerRegistration, pub: string): Promise<PushSubscription> {
  const applicationServerKey = keyBytes(pub)
  let sub = await reg.pushManager.getSubscription()
  if (sub && !matches(sub, applicationServerKey)) {
    await sub.unsubscribe()
    sub = null
  }
  return sub ?? reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey })
}

export async function saveSubscription(
  sub: PushSubscription, key: string, name: string, events: string[], previous?: string,
): Promise<void> {
  const { id } = await request<{ id: string }>('/api/push/subscriptions', {
    method: 'POST',
    body: { name, events, application_server_key: key, previous_id: previous, subscription: sub.toJSON() },
  })
  deviceId(id)
}

/** Only renew already authorized, locally known devices on an authenticated visible page. */
export async function syncPushDevice() {
  const previous = pushDevice.value
  if (resyncing || !previous || !pwa.registration.value?.active || !('PushManager' in window)
      || !('Notification' in window) || Notification.permission !== 'granted'
      || document.visibilityState !== 'visible') return
  resyncing = true
  try {
    const info = await request<PushInfo>('/api/push')
    if (!info.enabled || !info.public_key || pushDevice.value !== previous) return
    const known = info.devices?.find((d) => d.id === previous)
    const reg = pwa.registration.value
    if (!reg?.active) return
    if (!known) {
      // Admin revoked this device; never re-enroll automatically.
      deviceId(null)
      await (await reg.pushManager.getSubscription())?.unsubscribe()
      return
    }
    const sub = await reg.pushManager.getSubscription()
    if (sub && !known.needs_renewal && matches(sub, keyBytes(info.public_key))
        && await endpointId(sub) === previous) {
      renewalNeeded.value = false
      return
    }
    const newSub = await browserSubscription(reg, info.public_key)
    if (pushDevice.value !== previous) return
    await saveSubscription(newSub, info.public_key, known.name, known.events, previous)
  } catch {
    // Offline, stale session, or browser requiring another user gesture.
    renewalNeeded.value = true
  } finally {
    resyncing = false
  }
}
