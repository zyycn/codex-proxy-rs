<script setup lang="ts">
import { Play } from '@lucide/vue'

defineProps<{ title: string }>()
</script>

<template>
  <details class="group/disclosure min-w-0 rounded-z-card bg-z-fill-quaternary">
    <summary class="flex min-w-0 cursor-pointer list-none items-center gap-1.5 rounded-z-card px-4 py-3.5 text-z-sm leading-snug text-z-text-secondary focus-visible:outline-2 focus-visible:outline-z-primary [&::-webkit-details-marker]:hidden">
      <Play aria-hidden="true" class="size-2.5 shrink-0 fill-current group-open/disclosure:rotate-90" />
      <strong class="shrink-0 font-heavy">{{ title }}</strong>
      <slot name="summary" />
    </summary>
    <div class="min-w-0 px-4 pb-3.5">
      <slot />
    </div>
  </details>
</template>
