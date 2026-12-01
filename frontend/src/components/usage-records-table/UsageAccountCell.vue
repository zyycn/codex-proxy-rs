<script setup lang="ts">
import type { UsageAccountIdentity } from './presenter'
import { computed } from 'vue'
import { usageAccountDisplay } from './presenter'

const props = defineProps<{ record: UsageAccountIdentity }>()
const display = computed(() => usageAccountDisplay(props.record))
</script>

<template>
  <span class="block max-w-full truncate text-z-sm leading-none font-bold text-z-text" :title="display.primary">
    {{ display.primary }}
  </span>
  <span v-if="display.secondary" class="mt-1 block max-w-full truncate font-mono text-z-xs text-z-text-secondary" :title="display.secondary">
    {{ display.secondary }}
  </span>
</template>
