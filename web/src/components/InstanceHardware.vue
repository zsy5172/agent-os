<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { HardwareEnabled, InstanceHardware } from '@/api/types'

// 实例设置里的“硬件”（24）：按节点列出已启用的硬件，勾选即授权，取消即收回。

const props = defineProps<{ instance: string }>()
const data = ref<InstanceHardware | null>(null)
const error = ref<string | null>(null)
const busy = ref<string | null>(null)

async function load() {
  try {
    data.value = await api.instanceHardware(props.instance)
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  }
}
watch(() => props.instance, () => void load(), { immediate: true })

const byNode = computed(() => {
  const m = new Map<string, HardwareEnabled[]>()
  for (const h of data.value?.items ?? []) {
    const l = m.get(h.node_id) ?? []
    l.push(h)
    m.set(h.node_id, l)
  }
  return [...m.entries()]
})

function mine(h: HardwareEnabled): boolean {
  return h.grant?.instance === props.instance
}

// U 盘挂在 /media/<名称>（第 4 批）
function isDisk(h: HardwareEnabled): boolean {
  return h.kind === 'usb' && h.label === 'USB 存储'
}

async function eject(h: HardwareEnabled) {
  busy.value = h.id
  error.value = null
  try {
    await api.ejectHardware(h.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}

async function toggle(h: HardwareEnabled) {
  busy.value = h.id
  error.value = null
  try {
    if (mine(h)) await api.revokeHardware(h.id, props.instance)
    else await api.grantHardware(h.id, props.instance)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = null
  }
}
</script>

<template>
  <section class="card stack">
    <h2>硬件</h2>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    <template v-if="data">
      <p v-if="data.gvisor" class="muted">改为虚拟机或容器后才能使用硬件。</p>
      <p v-else-if="!data.items.length" class="muted">还没有启用的硬件。在节点页启用后再来这里授权。</p>
      <template v-else>
        <div v-for="[node, list] in byNode" :key="node" class="stack">
          <div class="small muted">节点 {{ node }}</div>
          <label v-for="h in list" :key="h.id" class="check">
            <input
              type="checkbox"
              :checked="mine(h)"
              :disabled="!!busy || (!!h.grant && !mine(h))"
              @change="toggle(h)"
            />
            <code>{{ h.name }}</code> · {{ h.label }}
            <span v-if="h.grant && !mine(h)" class="small muted">（已授权给 {{ h.grant.name }}）</span>
            <span v-if="mine(h)" class="small muted">
              <template v-if="isDisk(h)">/media/{{ h.name }}</template>
              <template v-else>/dev/aos/{{ h.name }}</template>
              <template v-if="h.ejected">（已弹出，重新授权或实例重启后再接入）</template>
            </span>
            <button
              v-if="mine(h) && isDisk(h) && h.connected && !h.ejected"
              type="button"
              class="btn small"
              :disabled="!!busy"
              @click.prevent="eject(h)"
            >弹出</button>
          </label>
        </div>
      </template>
    </template>
  </section>
</template>
