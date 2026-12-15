<script setup lang="ts">
import type { Component } from 'vue'
import type { MetricTone } from '@/utils/metric'
import { ZCard, ZMotionIcon } from '@codex-proxy/ui'
import { metricToneIconClasses } from '@/utils/metric'

defineProps<{
  label: string
  value: string
  unit?: string
  detail: string
  iconPosition?: 'left' | 'right'
  icon: Component
  tone: MetricTone
}>()
</script>

<template>
  <ZCard as="article" padding="compact" class="flex min-h-23 min-w-0 items-start gap-3">
    <ZMotionIcon
      class="inline-flex size-9 shrink-0 items-center justify-center"
      :class="[metricToneIconClasses[tone], iconPosition === 'right' ? 'order-last ml-auto rounded-lg' : 'rounded-z']"
      aria-hidden="true"
    >
      <component :is="icon" class="size-4.5" />
    </ZMotionIcon>
    <div class="flex min-w-0 flex-col gap-2">
      <span class="text-z-sm leading-none font-heavy text-z-text-secondary">{{ label }}</span>
      <strong class="font-mono leading-none font-extrabold wrap-anywhere tabular-nums text-z-text" :class="iconPosition === 'right' ? 'text-[26px]' : 'text-2xl'">
        {{ value }}<span v-if="unit" class="ml-0.5 font-sans text-z font-semibold text-z-text-secondary">{{ unit }}</span>
      </strong>
      <span class="text-z-sm leading-none font-emphasis wrap-anywhere text-z-text-quaternary">{{ detail }}</span>
    </div>
  </ZCard>
</template>
