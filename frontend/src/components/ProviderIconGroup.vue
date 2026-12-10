<script setup lang="ts">
import { computed } from 'vue'
import IconHintPopover from '@/components/IconHintPopover.vue'

import { accountPlatform, authenticationIcon, formatAuthenticationLabel } from '@/providers/catalog'

const props = withDefaults(
  defineProps<{
    provider?: string | null
    platformIcon?: string | null
    iconHints?: boolean
    showPlatformLabel?: boolean
    authenticationKind?: string | null
    size?: 'xs' | 'sm' | 'md'
  }>(),
  {
    size: 'md',
  },
)

const platform = computed(() => accountPlatform(props))
const authenticationIconComponent = computed(() => authenticationIcon(props.authenticationKind))
const showAuthenticationKind = computed(() => props.authenticationKind !== undefined)
const sizeClasses = {
  xs: { gap: 'gap-0.75', container: 'size-4.5 rounded-md', icon: 'size-2.5' },
  sm: { gap: 'gap-1', container: 'size-5 rounded-md', icon: 'size-3' },
  md: { gap: 'gap-2', container: 'size-7 rounded-lg', icon: 'size-3.25' },
}
const classes = computed(() => sizeClasses[props.size])

const authenticationLabel = computed(() => formatAuthenticationLabel(props.authenticationKind))
</script>

<template>
  <span class="inline-flex max-w-full items-center whitespace-nowrap" :class="classes.gap">
    <IconHintPopover
      :disabled="!iconHints"
      :label="platform.label"
      class="inline-flex shrink-0 items-center justify-center bg-z-fill-secondary/80 text-z-text"
      :class="classes.container"
    >
      <component :is="platform.icon" v-if="platform.icon" :class="classes.icon" />
      <span v-else class="text-[10px] font-heavy text-z-text-quaternary">?</span>
    </IconHintPopover>

    <span v-if="showPlatformLabel || !iconHints" :class="showPlatformLabel ? 'truncate text-z-sm font-bold text-z-text' : 'sr-only'">{{ platform.label }}</span>

    <IconHintPopover
      v-if="showAuthenticationKind"
      :disabled="!iconHints"
      :label="authenticationLabel"
      class="inline-flex shrink-0 items-center justify-center bg-z-fill-secondary/80 text-z-text"
      :class="classes.container"
    >
      <component :is="authenticationIconComponent" v-if="authenticationIconComponent" :class="classes.icon" />
      <span v-else class="text-[10px] font-heavy text-z-text-quaternary">?</span>
    </IconHintPopover>

    <span v-if="showAuthenticationKind && !iconHints" class="sr-only">，{{ authenticationLabel }}</span>
  </span>
</template>
