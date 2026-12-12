<script setup lang="ts">
import { ZInputNumber, ZSlider } from '@codex-proxy/ui'

import ThemeTokenLabel from './ThemeTokenLabel.vue'

defineProps<{
  label: string
  token: string
  value: number
  min: number
  max: number
  step?: number
  unit?: string
  overridden?: boolean
}>()

const emit = defineEmits<{
  change: [value: number]
  reset: []
}>()
</script>

<template>
  <div class="grid gap-3 rounded-z-lg bg-z-fill-quaternary px-3 py-3">
    <div class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-2">
      <ThemeTokenLabel :label="label" :token="token" :overridden="overridden" @reset="emit('reset')" />
      <ZInputNumber
        size="small"
        :model-value="value"
        :aria-label="label"
        :min="min"
        :max="max"
        :step="step ?? 1"
        :unit="unit ?? 'px'"
        @update:model-value="emit('change', $event)"
      />
    </div>
    <ZSlider
      :model-value="value"
      :min="min"
      :max="max"
      :step="step ?? 1"
      :aria-label="label"
      :unit="unit ?? 'px'"
      @update:model-value="emit('change', $event)"
    />
  </div>
</template>
