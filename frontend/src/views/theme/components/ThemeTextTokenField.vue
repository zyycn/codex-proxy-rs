<script setup lang="ts">
import { ZInput } from '@codex-proxy/ui'

import ThemeTokenLabel from './ThemeTokenLabel.vue'

defineProps<{
  label: string
  token: string
  value: string
  overridden: boolean
}>()

const emit = defineEmits<{
  change: [value: string]
  reset: []
}>()
</script>

<template>
  <div class="grid gap-2 rounded-z-lg bg-z-fill-quaternary px-3 py-3">
    <ThemeTokenLabel :label="label" :token="token" :overridden="overridden" @reset="emit('reset')" />
    <ZInput
      :model-value="value"
      :aria-label="label"
      class="font-mono"
      @update:model-value="emit('change', $event)"
    />
  </div>
</template>
