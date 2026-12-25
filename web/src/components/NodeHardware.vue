<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { HardwareDevice, HardwareEnabled, NodeHardware } from '@/api/types'
import { KIND_LABELS, deviceState, grantText, hasNet, interfaceLine, validName } from '@/lib/hardware'

// 节点的硬件（24）：识别结果、启用、改名和停用。授权在实例设置里。

const props = defineProps<{ node: string }>()
const data = ref<NodeHardware | null>(null)
const error = ref<string | null>(null)
const notice = ref<string | null>(null)
const busy = ref(false)
const expanded = ref<string | null>(null)

async function load() {
  try {
    data.value = await api.nodeHardware(props.node)
    error.value = null
  } catch (e) {
    error.value = errorText(e)
  }
}
watch(() => props.node, () => void load(), { immediate: true })

// 启用
const target = ref<HardwareDevice | null>(null)
const name = ref('')
const allowNet = ref(false)
const nameOk = computed(() => validName(name.value))
function startEnable(d: HardwareDevice) {
  target.value = d
  name.value = ''
  allowNet.value = false
  notice.value = null
}
async function enable() {
  if (!target.value || !nameOk.value) return
  busy.value = true
  try {
    const params: Record<string, unknown> = {}
    if (hasNet(target.value)) params.allow_net = allowNet.value
    const r = await api.enableHardware(props.node, target.value.id, name.value, params)
    notice.value = r.warning ?? null
    target.value = null
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}

async function disable(h: HardwareEnabled) {
  busy.value = true
  try {
    await api.disableHardware(h.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="stack">
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    <p v-if="notice" class="banner">{{ notice }}</p>
    <template v-if="data">
      <p v-if="!data.reported" class="muted">节点还没有上报硬件，或节点版本较旧，不支持硬件。</p>
      <template v-else>
        <p class="small muted">
          开放的种类：{{ (data.allow ?? []).map(k => KIND_LABELS[k]).join('、') || '无' }}
          <template v-if="data.allow_remote === false">；其他节点上的实例不能使用本机硬件</template>
        </p>
        <p class="small muted">USB 设备在本版本只能启用和授权，传给实例随下一批实现。</p>
        <table class="data" data-mobile="cards">
          <thead>
            <tr><th>名称</th><th>硬件</th><th>状态</th><th>授权给</th><th /></tr>
          </thead>
          <tbody>
            <template v-for="d in data.devices" :key="d.id">
              <tr>
                <td data-label="名称">{{ d.enabled?.name ?? '—' }}</td>
                <td data-label="硬件">
                  <button type="button" class="linkish" @click="expanded = expanded === d.id ? null : d.id">
                    {{ d.label }} · {{ d.detail }}
                  </button>
                  <div v-if="d.serial_tail" class="small muted">序列号 …{{ d.serial_tail }}</div>
                </td>
                <td data-label="状态">
                  {{ deviceState(d) }}
                  <div v-if="d.reason" class="small muted">{{ d.reason }}</div>
                </td>
                <td data-label="授权给">{{ d.enabled ? grantText(d.enabled) : '—' }}</td>
                <td data-label="操作" class="ops">
                  <button
                    v-if="!d.enabled && d.state === 'free' && d.supported"
                    type="button"
                    class="btn small"
                    :disabled="busy || !data.online"
                    @click="startEnable(d)"
                  >启用</button>
                  <button
                    v-if="d.enabled && !d.enabled.grant"
                    type="button"
                    class="btn small"
                    :disabled="busy"
                    @click="disable(d.enabled)"
                  >停用</button>
                </td>
              </tr>
              <tr v-if="expanded === d.id && d.interfaces.length">
                <td colspan="5" class="small muted">
                  <div v-for="l in interfaceLine(d)" :key="l">{{ l }}</div>
                </td>
              </tr>
            </template>
            <tr v-for="h in data.missing" :key="h.id">
              <td data-label="名称">{{ h.name }}</td>
              <td data-label="硬件">{{ h.label }} · {{ h.detail }}</td>
              <td data-label="状态">{{ data.online ? '已拔出' : '节点离线' }}</td>
              <td data-label="授权给">{{ grantText(h) }}</td>
              <td data-label="操作" class="ops">
                <button v-if="!h.grant" type="button" class="btn small" :disabled="busy" @click="disable(h)">停用</button>
              </td>
            </tr>
          </tbody>
        </table>
        <p v-if="data.gpio.length || data.i2c.length" class="small muted">
          GPIO 控制器 {{ data.gpio.length }} 个、I²C 总线 {{ data.i2c.length }} 条。添加引脚和地址随后续版本实现。
        </p>
      </template>
    </template>

    <form v-if="target" class="stack card" @submit.prevent="enable">
      <strong>启用 {{ target.label }} · {{ target.detail }}</strong>
      <label>
        名称
        <input v-model.trim="name" id="hw-name" autocomplete="off" placeholder="例如 meter" />
      </label>
      <p v-if="name && !nameOk" class="small error">只能含小写字母、数字和连字符，1–32 个字符。</p>
      <p v-if="target.by_port" class="small warn">这台设备没有序列号，授权跟着插口走，同型号的设备互换插口时分辨不出。</p>
      <label v-if="hasNet(target)" class="check">
        <input v-model="allowNet" type="checkbox" />
        允许网卡（只对虚拟机有效，实例会多出不受网络规则约束的出口）
      </label>
      <div class="row">
        <button type="submit" class="btn primary" :disabled="busy || !nameOk">启用</button>
        <button type="button" class="btn" @click="target = null">取消</button>
      </div>
    </form>
  </div>
</template>

<style scoped>
.linkish {
  background: none;
  border: 0;
  padding: 0;
  color: inherit;
  text-align: left;
  cursor: pointer;
  text-decoration: underline dotted;
}
.warn {
  color: var(--tone-orange);
}
</style>
