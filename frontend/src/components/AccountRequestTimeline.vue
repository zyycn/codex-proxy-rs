<script setup lang="ts">
import type { AccountRequestBar } from './account-usage-window/presenter'

defineProps<{
  bars: AccountRequestBar[]
  label: string
}>()
</script>

<template>
  <div
    class="flex items-stretch gap-px overflow-hidden rounded-full"
    role="img"
    :aria-label="label"
  >
    <span
      v-for="bar in bars"
      :key="bar.key"
      class="relative min-w-0 flex-1 bg-z-border-secondary"
    >
      <span
        class="absolute inset-x-0 bottom-0 bg-z-green-solid"
        :style="{ height: bar.height }"
      />
    </span>
  </div>
</template>
