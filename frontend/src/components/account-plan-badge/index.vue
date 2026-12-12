<script setup lang="ts">
import type { AccountUpstream } from '@/api'
import { computed } from 'vue'

import { stableVisualIndex } from '@/utils/color'
import AccountUpstreamBadge from './AccountUpstreamBadge.vue'

const props = withDefaults(
  defineProps<{
    planType?: string | null
    authenticationKind?: string
    upstream?: AccountUpstream | null
    upstreamPeer?: boolean | null
    upstreamHint?: boolean
    planTypeDisplay: string
    count?: number
    size?: 'xs' | 'sm' | 'md'
    wrap?: boolean
  }>(),
  {
    planType: null,
    size: 'md',
  },
)

const palettes = {
  blue: 'bg-z-blue-container-strong text-z-blue-on-container',
  green: 'bg-z-green-container-strong text-z-green-on-container',
  cyan: 'bg-z-cyan-container-strong text-z-cyan-on-container',
  orange: 'bg-z-orange-container-strong text-z-orange-on-container',
}

const fallbackPalettes = [
  palettes.blue,
  palettes.green,
  palettes.cyan,
  palettes.orange,
]

// 已知套餐按展示名配色，Provider 的不同别名共享颜色
const planPalettes = new Map([
  ['api', palettes.cyan],
  ['free', palettes.cyan],
  ['go', palettes.cyan],
  ['plus', palettes.blue],
  ['prolite', 'bg-z-purple-container text-z-purple-on-container'],
  ['pro', 'plan-pro text-z-purple-on-container'],
  ['promax', 'bg-z-purple-container-strong text-z-purple-on-container'],
  ['business', palettes.orange],
  ['business premium', palettes.orange],
  ['enterprise', palettes.blue],
  ['enterprise (automation)', palettes.blue],
  ['edu', palettes.green],
  ['edu plus', palettes.green],
  ['edu pro', palettes.green],
  ['academic researchers', palettes.cyan],
  ['academic researchers plus', palettes.cyan],
])

const displayText = computed(() => {
  if (props.authenticationKind === 'api_key')
    return 'API'
  if (props.authenticationKind === 'siwc' && !props.planType?.trim())
    return 'Agent'
  return props.planTypeDisplay
})

const sizes = {
  xs: { text: 'text-[10px] font-bold', singleLine: 'h-4.5 px-1.5' },
  sm: { text: 'text-z-xs font-bold', singleLine: 'h-5 px-1.75' },
  md: { text: 'text-z-xs font-heavy', singleLine: 'h-5.5 px-2' },
}

const appearanceClasses = computed(() => {
  const key = props.planType?.trim().toLowerCase() || ''
  const palette = planPalettes.get(displayText.value?.trim().toLowerCase() || key)
    ?? fallbackPalettes[stableVisualIndex(key, fallbackPalettes.length)]
  return ['rounded-md', palette]
})
</script>

<template>
  <AccountUpstreamBadge v-if="upstreamPeer || upstream?.discovered" :size="size" :show-hint="upstreamHint" />
  <span v-else-if="!displayText" class="text-z-text-quaternary">—</span>
  <span
    v-else-if="wrap"
    class="line-clamp-3 max-w-full text-center text-balance wrap-anywhere whitespace-normal"
    :class="[sizes[size].text, size === 'xs' ? 'py-0.5 leading-3.5' : 'py-0.75 leading-4']"
  >
    <span class="box-decoration-clone" :class="[appearanceClasses, size === 'xs' ? 'px-1 py-0.5' : 'px-1.25 py-0.75']">
      {{ displayText }}
      <span v-if="count !== undefined" class="tabular-nums">{{ count }}</span>
    </span>
  </span>
  <span
    v-else
    class="inline-flex min-w-0 max-w-full items-center justify-center gap-1 whitespace-nowrap leading-none"
    :class="[appearanceClasses, sizes[size].text, sizes[size].singleLine]"
  >
    <span class="truncate">{{ displayText }}</span>
    <span v-if="count !== undefined" class="shrink-0 tabular-nums">{{ count }}</span>
  </span>
</template>

<style scoped>
.plan-pro {
  background-color: color-mix(in srgb, var(--z-color-purple-container), var(--z-color-purple-container-strong));
}
</style>
