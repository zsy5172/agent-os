<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useRouter } from 'vue-router'
import { api, newKey } from '@/api'
import { ApiError, errorText } from '@/api/client'
import type { CodexAccount, Meta, NodeSummary } from '@/api/types'
import InstanceForm from '@/components/InstanceForm.vue'
import { createInput, emptyForm, type InstanceFormState } from '@/lib/instanceForm'
import { useInstances } from '@/stores/instances'

const store = useInstances()
const router = useRouter()
const meta = ref<Meta | null>(null)
const accounts = ref<CodexAccount[]>([])
const nodes = ref<NodeSummary[]>([])
const form = ref<InstanceFormState | null>(null)
const formRef = ref<InstanceType<typeof InstanceForm> | null>(null)
const start = ref(true)
const saving = ref(false)
const error = ref<string | null>(null)
const fieldErrors = ref<Record<string, string>>({})

// 同一份请求体重试时沿用幂等键，内容改过则换新键。
let key = newKey()
let lastBody = ''

const full = computed(
  () => !!meta.value && store.list !== null && store.list.counts.total >= meta.value.max_instances,
)

onMounted(async () => {
  try {
    meta.value = await store.loadMeta()
    form.value = emptyForm(meta.value)
  } catch (e) {
    error.value = errorText(e)
  }
  try {
    accounts.value = (await api.accounts()).items
  } catch {
    accounts.value = []
  }
  try {
    nodes.value = (await api.nodes()).items
    // 本机执行关闭时默认选第一个可用节点（18）。
    const first = nodes.value.find((n) => n.available)
    if (form.value && first && !nodes.value.some((n) => n.available && n.id === form.value!.node_id)) {
      form.value.node_id = first.id
      if (first.base_systems.length && !first.base_systems.includes(form.value.runtime.base_system)) {
        form.value.runtime.base_system = first.base_systems[0]!
      }
    }
    // 运行方式默认用所选节点隔离最强的一种（25）。
    const chosen = nodes.value.find((n) => n.id === form.value?.node_id)
    if (form.value && chosen?.isolation?.available.length) {
      form.value.runtime.isolation = chosen.isolation.available[0]
    }
  } catch (e) {
    error.value = errorText(e)
  }
})

async function submit() {
  if (!form.value) return
  const body = createInput(form.value, start.value)
  const json = JSON.stringify(body)
  if (json !== lastBody) {
    key = newKey()
    lastBody = json
  }
  saving.value = true
  error.value = null
  fieldErrors.value = {}
  try {
    const d = await api.create(body, key)
    await store.refresh()
    await router.push({ name: 'conversation', params: { id: d.id } })
  } catch (e) {
    if (
      e instanceof ApiError &&
      (e.code === 'invalid_field' || e.code === 'isolation_unavailable') &&
      typeof e.body.field === 'string'
    ) {
      fieldErrors.value = { [e.body.field]: e.message }
      error.value = '有字段没有通过检查，见下方标红处。'
    } else if (e instanceof ApiError && e.code.startsWith('node_')) {
      fieldErrors.value = { node_id: e.message }
      error.value = errorText(e)
    } else {
      error.value = errorText(e)
    }
  } finally {
    saving.value = false
  }
}
</script>

<template>
  <div class="page new">
    <h1>新建实例</h1>
    <p v-if="full" class="banner">已达到实例上限 {{ meta?.max_instances }} 个，归档不用的实例后再新建。</p>
    <p v-if="error" class="banner error" role="alert">{{ error }}</p>
    <form v-if="form && meta" @submit.prevent="submit">
      <InstanceForm
        ref="formRef"
        v-model="form"
        :meta="meta"
        :accounts="accounts"
        :nodes="nodes"
        :field-errors="fieldErrors"
      />
      <div class="actions row">
        <label class="check">
          <input v-model="start" type="checkbox" />
          创建后立即启用
        </label>
        <span class="spacer" />
        <RouterLink to="/" class="btn">取消</RouterLink>
        <button type="submit" class="btn primary" :disabled="saving || full || !(formRef?.valid ?? false)">
          {{ saving ? '创建中…' : '创建' }}
        </button>
      </div>
    </form>
    <p v-else-if="!error" class="muted">读取中…</p>
  </div>
</template>

<style scoped>
.new {
  max-width: 900px;
}
h1 {
  font-size: 20px;
}
.actions {
  margin-top: 16px;
}
.check {
  display: flex;
  gap: 6px;
  align-items: center;
}
a.btn {
  text-decoration: none;
}
</style>
