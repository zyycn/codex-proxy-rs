<script setup lang="ts">
import { ZIconButton, ZTooltip } from '@codex-proxy/ui'

defineOptions({ inheritAttrs: false })
defineProps<{ label: string }>()
</script>

<template>
  <ZTooltip v-slot="{ close }" :content="label" placement="top" effect="light" :offset="6" :show-after="500" :hide-after="0">
    <ZIconButton v-bind="$attrs" text size="small" class="h-6" :aria-label="label" @click="close">
      <template v-if="$slots.loading" #loading>
        <slot name="loading" />
      </template>
      <slot />
    </ZIconButton>
  </ZTooltip>
</template>
