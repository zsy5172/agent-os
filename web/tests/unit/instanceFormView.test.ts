import { describe, expect, it } from 'vitest'
import { reactive } from 'vue'
import { mount } from '@vue/test-utils'
import InstanceForm from '@/components/InstanceForm.vue'
import { emptyForm } from '@/lib/instanceForm'
import type { Meta, NodeSummary } from '@/api/types'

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

const node = (
  id: string,
  available: boolean,
  base_systems: string[],
  isolation: NodeSummary['isolation'] = { available: ['container'], unavailable: [] },
): NodeSummary => ({
  id,
  name: id === 'local' ? '本机' : id,
  kind: id === 'local' ? 'local' : 'remote',
  status: 'active',
  online: available,
  endpoints_digest: null,
  endpoints_synced: false,
  checks: [],
  available,
  problem: available ? null : 'node_offline：未连接',
  arch: 'x86_64',
  version: '0', protocol: null,
  base_systems,
  isolation,
  kvm_hint: false,
  relay: null,
  instances: 0,
  last_seen_at: null,
  created_at: '2026-12-18T00:00:00Z',
  revoked_at: null,
})

describe('InstanceForm 所属节点', () => {
  it('新建时只列可用节点，换节点后基础系统跟着换', async () => {
    const form = reactive({ ...emptyForm(meta), name: 'x' })
    const nodes = [node('local', true, ['debian-13']), node('n1', true, ['ubuntu-24.04']), node('n2', false, [])]
    const w = mount(InstanceForm, { props: { meta, accounts: [], nodes, modelValue: form } })
    const sel = w.get('#f-node')
    expect(sel.findAll('option').map((o) => o.attributes('value'))).toEqual(['local', 'n1'])
    await sel.setValue('n1')
    expect(form.node_id).toBe('n1')
    expect(form.runtime.base_system).toBe('ubuntu-24.04')
    w.unmount()
  })

  it('运行方式按所选节点列出，换节点后默认选隔离最强的一种', async () => {
    const form = reactive({ ...emptyForm(meta), name: 'x' })
    const nodes = [
      node('local', true, ['debian-13'], { available: ['kvm', 'container'], unavailable: [] }),
      node('n1', true, ['debian-13'], {
        available: ['container'],
        unavailable: [{ isolation: 'kvm', reason: '没有 /dev/kvm' }],
      }),
    ]
    const w = mount(InstanceForm, { props: { meta, accounts: [], nodes, modelValue: form } })
    expect(w.get('#f-iso').findAll('option').map((o) => o.attributes('value'))).toEqual(['kvm', 'container'])
    await w.get('#f-node').setValue('n1')
    expect(form.runtime.isolation).toBe('container')
    expect(w.text()).toContain('虚拟机：没有 /dev/kvm')
    w.unmount()
  })

  it('设置页只显示所属节点，不能修改', () => {
    const form = { ...emptyForm(meta), name: 'x', node_id: 'n1' }
    const w = mount(InstanceForm, {
      props: { meta, accounts: [], nodes: [node('n1', true, ['debian-13'])], editing: true, modelValue: form },
    })
    expect(w.get('#f-node').element.tagName).toBe('INPUT')
    expect(w.get('#f-node').attributes('disabled')).toBeDefined()
    w.unmount()
  })
})
