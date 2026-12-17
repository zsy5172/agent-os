<script setup lang="ts">
import { computed } from 'vue'
import { stateInfo } from '@/lib/states'

const props = withDefaults(defineProps<{ state: string; short?: boolean }>(), { short: false })
const info = computed(() => stateInfo(props.state))
</script>

<template>
  <span class="state" :class="[`tone-${info.tone}`, { busy: info.busy }]">
    <span class="dot" aria-hidden="true" />
    <span class="text">{{ short ? info.short : info.label }}</span>
  </span>
</template>

<style scoped>
.state {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  white-space: nowrap;
}
.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: currentColor;
  flex: none;
}
.busy .dot {
  animation: pulse 1.2s ease-in-out infinite;
}
@keyframes pulse {
  50% {
    opacity: 0.3;
  }
}
.tone-gray {
  color: var(--tone-gray);
}
.tone-blue {
  color: var(--tone-blue);
}
.tone-green {
  color: var(--tone-green);
}
.tone-yellow {
  color: var(--tone-yellow);
}
.tone-orange {
  color: var(--tone-orange);
}
.tone-red {
  color: var(--tone-red);
}
</style>
