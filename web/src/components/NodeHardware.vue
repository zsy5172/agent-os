<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { api } from '@/api'
import { errorText } from '@/api/client'
import type { HardwareActivity, HardwareDevice, HardwareEnabled, NodeHardware, UsbipDevice } from '@/api/types'
import {
  KIND_LABELS,
  deviceState,
  gpioParams,
  grantText,
  interfaceLine,
  opText,
  parseAddress,
  validName,
} from '@/lib/hardware'

// 节点的硬件（24）：识别结果、启用、改名和停用，添加 GPIO 引脚和 I²C 地址。授权在实例设置里。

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
const nameOk = computed(() => validName(name.value))
function startEnable(d: HardwareDevice) {
  target.value = d
  adding.value = null
  addingSource.value = false
  name.value = ''
  notice.value = null
}
async function enable() {
  if (!target.value || !nameOk.value) return
  busy.value = true
  try {
    const r = await api.enableHardware(props.node, target.value.id, name.value, {})
    notice.value = r.warning ?? null
    target.value = null
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}

// 添加 GPIO 引脚和 I²C 地址（第 3 批）
const adding = ref<'gpio' | 'i2c' | null>(null)
const controller = ref('')
const number = ref('')
const direction = ref<'in' | 'out'>('out')
const activeLow = ref(false)
const bias = ref<'as-is' | 'pull-up' | 'pull-down' | 'disabled'>('as-is')
const safe = ref(0)
const grace = ref(10)
const controllers = computed(() => (adding.value === 'gpio' ? data.value?.gpio : data.value?.i2c) ?? [])
const chosen = computed(() => controllers.value.find(c => c.id === controller.value))
const numberValue = computed<number | null>(() => {
  if (adding.value === 'i2c') return parseAddress(number.value)
  const n = Number.parseInt(number.value, 10)
  if (!/^\d+$/.test(number.value.trim()) || Number.isNaN(n)) return null
  const lines = chosen.value?.lines
  return lines !== undefined && n >= lines ? null : n
})
const addOk = computed(() => nameOk.value && !!chosen.value && numberValue.value !== null && grace.value >= 0 && grace.value <= 3600)
function startAdd(kind: 'gpio' | 'i2c') {
  adding.value = kind
  target.value = null
  addingSource.value = false
  controller.value = (kind === 'gpio' ? data.value?.gpio : data.value?.i2c)?.[0]?.id ?? ''
  number.value = ''
  name.value = ''
  direction.value = 'out'
  activeLow.value = false
  bias.value = 'as-is'
  safe.value = 0
  grace.value = 10
  notice.value = null
}
async function add() {
  if (!adding.value || !addOk.value) return
  busy.value = true
  try {
    const body: Record<string, unknown> = { kind: adding.value, controller: controller.value, name: name.value }
    if (adding.value === 'gpio') {
      body.line = numberValue.value
      body.params = {
        direction: direction.value,
        active_low: activeLow.value,
        bias: bias.value,
        safe: direction.value === 'out' ? safe.value : 0,
        grace_secs: grace.value,
      }
    } else {
      body.address = numberValue.value
    }
    await api.addHardware(props.node, body)
    adding.value = null
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}

// USB/IP 来源（第 5 批）
const addingSource = ref(false)
const srcHost = ref('')
const srcPort = ref(3240)
const srcBus = ref('')
const addressOk = computed(
  () =>
    /^[A-Za-z0-9.:\[\]-]{1,253}$/.test(srcHost.value) &&
    Number.isInteger(srcPort.value) && srcPort.value >= 1 && srcPort.value <= 65535,
)
const sourceOk = computed(() => addressOk.value && /^[0-9][0-9.-]{0,30}$/.test(srcBus.value))
const offered = ref<UsbipDevice[] | null>(null)
const listError = ref('')
const listing = ref(false)
let lookup: AbortController | undefined
const listedBus = computed({
  get: () => offered.value?.some(d => d.busid === srcBus.value) ? srcBus.value : '',
  set: (value: string) => { srcBus.value = value },
})
function usbId(n: number) {
  return n.toString(16).padStart(4, '0')
}
function clearList() {
  // 切换来源时旧地址的响应和选择均不能用于新地址。
  if (listedBus.value) srcBus.value = ''
  lookup?.abort()
  lookup = undefined
  listing.value = false
  listError.value = ''
  offered.value = null
}
watch([() => props.node, addingSource, srcHost, srcPort], clearList, { flush: 'sync' })
onBeforeUnmount(clearList)
async function listDevices() {
  if (busy.value || listing.value || !addressOk.value) return
  clearList()
  const request = new AbortController()
  lookup = request
  listing.value = true
  try {
    const { items } = await api.listUsbipDevices(props.node, { host: srcHost.value, port: srcPort.value }, request.signal)
    if (!request.signal.aborted) offered.value = items
  } catch (e) {
    if (!request.signal.aborted) listError.value = errorText(e)
  } finally {
    if (lookup === request) {
      lookup = undefined
      listing.value = false
    }
  }
}
function startSource() {
  addingSource.value = true
  adding.value = null
  target.value = null
  srcHost.value = ''
  srcPort.value = 3240
  srcBus.value = ''
  notice.value = null
}
async function addSource() {
  if (!sourceOk.value) return
  busy.value = true
  try {
    await api.addUsbipSource(props.node, { host: srcHost.value, port: srcPort.value, busid: srcBus.value })
    addingSource.value = false
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}
async function removeSource(d: HardwareDevice) {
  busy.value = true
  try {
    await api.removeUsbipSource(d.id)
    await load()
  } catch (e) {
    error.value = errorText(e)
  } finally {
    busy.value = false
  }
}

// GPIO 最近的写操作
const activityOf = ref<string | null>(null)
const activity = ref<HardwareActivity | null>(null)
async function showActivity(h: HardwareEnabled) {
  if (activityOf.value === h.id) {
    activityOf.value = null
    return
  }
  activityOf.value = h.id
  activity.value = null
  try {
    activity.value = await api.hardwareActivity(h.id)
  } catch (e) {
    error.value = errorText(e)
  }
}
function opTime(at: number): string {
  return new Date(at).toLocaleString()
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
                  <button
                    v-if="d.source && !d.enabled"
                    type="button"
                    class="btn small"
                    :disabled="busy"
                    @click="removeSource(d)"
                  >移除</button>
                </td>
              </tr>
              <tr v-if="expanded === d.id && d.interfaces.length">
                <td colspan="5" class="small muted">
                  <div v-for="l in interfaceLine(d)" :key="l">{{ l }}</div>
                </td>
              </tr>
            </template>
            <template v-for="h in data.added" :key="h.id">
              <tr>
                <td data-label="名称">{{ h.name }}</td>
                <td data-label="硬件">
                  {{ h.label }} · {{ h.detail }}
                  <div v-if="h.kind === 'gpio'" class="small muted">{{ gpioParams(h.params) }}</div>
                </td>
                <td data-label="状态">{{ !data.online ? '节点离线' : h.grant ? '已授权' : '已启用' }}</td>
                <td data-label="授权给">{{ grantText(h) }}</td>
                <td data-label="操作" class="ops">
                  <button v-if="h.kind === 'gpio'" type="button" class="btn small" @click="showActivity(h)">最近操作</button>
                  <button v-if="!h.grant" type="button" class="btn small" :disabled="busy" @click="disable(h)">停用</button>
                </td>
              </tr>
              <tr v-if="activityOf === h.id">
                <td colspan="5" class="small">
                  <template v-if="activity">
                    <div class="muted">{{ activity.connected ? '已接通' : '未接通' }}<template v-if="activity.error">；节点离线，看不到最近操作</template></div>
                    <div v-if="!activity.ops.length && !activity.error" class="muted">还没有写操作。</div>
                    <div v-for="(o, i) in [...activity.ops].reverse().slice(0, 50)" :key="i">{{ opTime(o.at) }} · {{ opText(o) }}</div>
                  </template>
                  <span v-else class="muted">读取中…</span>
                </td>
              </tr>
            </template>
            <tr v-for="h in data.missing" :key="h.id">
              <td data-label="名称">{{ h.name }}</td>
              <td data-label="硬件">{{ h.label }} · {{ h.detail }}</td>
              <td data-label="状态">{{ h.conflict ? '序列号重复，已停用' : data.online ? '已拔出' : '节点离线' }}</td>
              <td data-label="授权给">{{ grantText(h) }}</td>
              <td data-label="操作" class="ops">
                <button v-if="!h.grant" type="button" class="btn small" :disabled="busy" @click="disable(h)">停用</button>
              </td>
            </tr>
          </tbody>
        </table>
        <div class="row">
          <button v-if="data.gpio.length" type="button" class="btn small" :disabled="busy || !data.online" @click="startAdd('gpio')">添加 GPIO 引脚</button>
          <button v-if="data.i2c.length" type="button" class="btn small" :disabled="busy || !data.online" @click="startAdd('i2c')">添加 I²C 地址</button>
          <button
            v-if="data.allow_usbip !== false"
            type="button"
            class="btn small"
            :disabled="busy || !data.online"
            @click="startSource"
          >添加 USB/IP 来源</button>
        </div>
      </template>
    </template>

    <form v-if="addingSource" class="stack card" @submit.prevent="addSource">
      <strong>添加 USB/IP 来源</strong>
      <p class="small muted">另一台运行 usbipd 的机器上的 USB 设备，由这个节点导入后传给实例。USB/IP 服务没有认证，来源和节点之间不加密，只在可信的局域网里使用。</p>
      <label>
        地址
        <input v-model.trim="srcHost" autocomplete="off" placeholder="例如 192.168.1.20" />
      </label>
      <label>
        端口
        <input v-model.number="srcPort" type="number" min="1" max="65535" />
      </label>
      <div class="row">
        <button type="button" class="btn small" :disabled="busy || listing || !addressOk" @click="listDevices">
          {{ listing ? '正在加载…' : '加载设备列表' }}
        </button>
      </div>
      <p v-if="listError" class="small error" role="alert">加载失败：{{ listError }} 可手动填写总线号。</p>
      <p v-else-if="offered?.length === 0" class="small muted" role="status">未列出设备。可手动填写总线号。</p>
      <label v-else-if="offered?.length">
        可用设备
        <select v-model="listedBus">
          <option value="">选择设备或手动填写总线号</option>
          <option v-for="d in offered" :key="d.busid" :value="d.busid">
            {{ d.busid }} · {{ usbId(d.vendor) }}:{{ usbId(d.product) }}
          </option>
        </select>
      </label>
      <label>
        总线号
        <input v-model.trim="srcBus" autocomplete="off" placeholder="例如 1-1.2" />
      </label>
      <div class="row">
        <button type="submit" class="btn primary" :disabled="busy || !sourceOk">添加</button>
        <button type="button" class="btn" @click="addingSource = false">取消</button>
      </div>
    </form>

    <form v-if="adding" class="stack card" @submit.prevent="add">
      <strong>{{ adding === 'gpio' ? '添加 GPIO 引脚' : '添加 I²C 地址' }}</strong>
      <label>
        {{ adding === 'gpio' ? '控制器' : '总线' }}
        <select v-model="controller">
          <option v-for="c in controllers" :key="c.id" :value="c.id">
            {{ c.label }}<template v-if="c.lines"> · {{ c.lines }} 个引脚</template>
          </option>
        </select>
      </label>
      <label>
        {{ adding === 'gpio' ? '引脚号' : '从机地址' }}
        <input v-model.trim="number" autocomplete="off" :placeholder="adding === 'gpio' ? '例如 73' : '例如 0x44'" />
      </label>
      <p v-if="number && numberValue === null" class="small error">
        {{ adding === 'gpio' ? '引脚号超出范围。' : '地址须在 0x08–0x77。' }}
      </p>
      <p v-if="adding === 'i2c' && chosen?.registered?.length" class="small muted">
        内核已登记的地址不能添加：{{ chosen.registered.map(a => '0x' + a.toString(16).padStart(2, '0')).join('、') }}
      </p>
      <label>
        名称
        <input v-model.trim="name" autocomplete="off" placeholder="例如 pump" />
      </label>
      <p v-if="name && !nameOk" class="small error">只能含小写字母、数字和连字符，1–32 个字符。</p>
      <template v-if="adding === 'gpio'">
        <label>
          方向
          <select v-model="direction">
            <option value="out">输出</option>
            <option value="in">输入</option>
          </select>
        </label>
        <label class="check">
          <input v-model="activeLow" type="checkbox" />
          高低电平反转
        </label>
        <label>
          上下拉
          <select v-model="bias">
            <option value="as-is">保持原样</option>
            <option value="pull-up">上拉</option>
            <option value="pull-down">下拉</option>
            <option value="disabled">不上下拉</option>
          </select>
        </label>
        <template v-if="direction === 'out'">
          <label>
            安全值
            <select v-model.number="safe">
              <option :value="0">0</option>
              <option :value="1">1</option>
            </select>
          </label>
          <label>
            断开多少秒后置为安全值
            <input v-model.number="grace" type="number" min="0" max="3600" />
          </label>
          <p class="small muted">收回授权或实例停止时立即置为安全值。</p>
        </template>
      </template>
      <div class="row">
        <button type="submit" class="btn primary" :disabled="busy || !addOk">添加</button>
        <button type="button" class="btn" @click="adding = null">取消</button>
      </div>
    </form>

    <form v-if="target" class="stack card" @submit.prevent="enable">
      <strong>启用 {{ target.label }} · {{ target.detail }}</strong>
      <label>
        名称
        <input v-model.trim="name" id="hw-name" autocomplete="off" placeholder="例如 meter" />
      </label>
      <p v-if="name && !nameOk" class="small error">只能含小写字母、数字和连字符，1–32 个字符。</p>
      <p v-if="target.by_port" class="small warn">这台设备没有序列号，授权跟着插口走，同型号的设备互换插口时分辨不出。</p>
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
