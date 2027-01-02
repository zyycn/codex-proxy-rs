<script setup lang="ts">
import { ZScrollbar } from '@codex-proxy/ui'
import { useResizeObserver } from '@vueuse/core'
import { shallowRef, useTemplateRef } from 'vue'

defineProps<{ summary: string, details: string[], inline: boolean }>()

// 单条动态文案沿用通知的实际字号与宽度，完整放得下才直接显示
const measurement = useTemplateRef<HTMLSpanElement>('measurement')
const fits = shallowRef(false)
useResizeObserver(measurement, ([{ target }]) => {
  fits.value = target.clientWidth > 0 && target.scrollWidth <= target.clientWidth
})
</script>

<template>
  <span
    v-if="inline" ref="measurement" class="block whitespace-nowrap [contain:inline-size]"
    :class="{ 'invisible h-0 overflow-hidden': !fits }" :aria-hidden="!fits"
  >
    {{ details[0] }}
  </span>
  <details v-if="!fits" class="min-w-0">
    <summary class="block cursor-pointer list-none rounded-z-sm hover:text-z-text hover:underline focus-visible:outline-2 focus-visible:outline-z-primary [&::-webkit-details-marker]:hidden">
      {{ summary }}
    </summary>
    <ZScrollbar max-height="min(14rem, 40dvh)" role="region" :aria-label="summary">
      <ul class="m-0 grid list-none gap-1.5 pt-2 pr-2 pl-0 leading-relaxed font-normal select-text">
        <li v-for="(detail, index) in details" :key="index">
          {{ detail }}
        </li>
      </ul>
    </ZScrollbar>
  </details>
</template>
