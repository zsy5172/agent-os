import { describe, expect, it } from 'vitest'
import { mount } from '@vue/test-utils'
import InstanceForm from '@/components/InstanceForm.vue'
import { emptyForm } from '@/lib/instanceForm'
import type { Meta } from '@/api/types'

const meta = {
  backends: ['native', 'codex'],
  base_systems: ['debian-13'],
  codex: { configured: false, problem: null, version: null },
  default_prompt: '这是你的 Linux 电脑。',
  default_runtime: { base_system: 'debian-13', cpu: 2, memory_mb: 4096, network: 'lan', pids: 4096 },
  driver: 'sim',
  limits: {
    agents_snapshot_bytes: 32768,
    codex_prompt_chars: 20000,
    description_chars: 500,
    index_snapshot_bytes: 25600,
    index_snapshot_lines: 200,
    memory_file_bytes: 262144,
    message_bytes: 65536,
    prompt_bytes: 65536,
  },
  max_instances: 20,
  model_connections: [{ name: 'example', kind: 'openai', models: ['m'], context_tokens: 128000, max_output_tokens: 8192 }],
} as unknown as Meta

function formValid(runtime: Partial<Meta['default_runtime']>) {
  const form = { ...emptyForm(meta), name: 'x' }
  form.runtime = { ...form.runtime, ...runtime }
  const host = document.createElement('form')
  document.body.appendChild(host)
  const w = mount(InstanceForm, { props: { meta, accounts: [], modelValue: form }, attachTo: host })
  const ok = host.checkValidity()
  w.unmount()
  host.remove()
  return ok
}

describe('InstanceForm 浏览器校验', () => {
  it('默认资源限制能通过表单的原生校验', () => {
    expect(formValid({})).toBe(true)
  })

  it('任意小数 CPU 与非 256 倍数的内存可以提交', () => {
    expect(formValid({ cpu: 1.25, memory_mb: 3000 })).toBe(true)
  })

  it('超出后端范围的值被拦下', () => {
    expect(formValid({ memory_mb: 32 })).toBe(false)
    expect(formValid({ pids: 8 })).toBe(false)
  })
})
