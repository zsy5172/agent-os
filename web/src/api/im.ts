import { request } from './client'

const enc = encodeURIComponent
const entryPath = (name: string) => `/api/im/entries/${enc(name)}`
const chatPath = (chat: ImChat) => `/api/im/chats/${enc(chat.entry)}/${enc(chat.chat_key)}`

export interface ImEntry {
  name: string
  adapter: string
  public_id: string
  secret_set: boolean
  max_attachment_bytes: number
  enabled: boolean
  state: string
  state_since: string | null
  last_outage: [string, string] | null
  last_error: string | null
}

export interface ImChat {
  entry: string
  chat_key: string
  kind: string
  instance_id: string | null
  label: string | null
  state: string
  first_seen: string
}

export interface ImRejected {
  route: string
  user_id: string
  last_at: string
  count: number
}

interface EntrySettings {
  public_id: string
  secret?: string
  max_attachment_bytes: number
  enabled: boolean
}

export const imApi = {
  entries: () => request<{ items: ImEntry[] }>('/api/im/entries'),
  chats: () => request<{ items: ImChat[] }>('/api/im/chats'),
  create: (body: EntrySettings & { name: string; adapter: string; secret: string }) =>
    request<ImEntry>('/api/im/entries', { method: 'POST', body }),
  update: (name: string, body: EntrySettings) =>
    request<ImEntry>(entryPath(name), { method: 'PUT', body }),
  remove: (name: string) => request<void>(entryPath(name), { method: 'DELETE' }),
  bind: (chat: ImChat, instance_id: string, label: string | null) =>
    request<void>(`${chatPath(chat)}/binding`, { method: 'PUT', body: { instance_id, label } }),
  unbind: (chat: ImChat) =>
    request<void>(`${chatPath(chat)}/binding`, { method: 'DELETE' }),
  operators: (chat: ImChat) => request<{ items: { user_id: string }[] }>(`${chatPath(chat)}/operators`),
  saveOperators: (chat: ImChat, user_ids: string[]) =>
    request<{ items: { user_id: string }[] }>(`${chatPath(chat)}/operators`, {
      method: 'PUT', body: { user_ids },
    }),
  rejections: (entry: string) =>
    request<{ items: ImRejected[] }>('/api/im/rejections', { query: { entry } }),
  names: (entry: string) =>
    request<{ items: { user_id: string; name: string }[] }>(`/api/im/names/${enc(entry)}`),
  saveNames: (entry: string, names: Record<string, string>) =>
    request<void>(`/api/im/names/${enc(entry)}`, { method: 'PUT', body: { names } }),
}
