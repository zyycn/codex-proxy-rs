<script setup lang="ts">
import { ZPopover } from '@codex-proxy/ui'
import { useTemplateRef } from 'vue'

defineOptions({ inheritAttrs: false })
defineProps<{ label: string, disabled?: boolean }>()

const popover = useTemplateRef('popover')
</script>

<template>
  <span v-if="disabled" v-bind="$attrs"><slot /></span>
  <ZPopover
    v-else
    ref="popover"
    :trigger="$slots.reference ? 'hover' : 'hover-click'"
    placement="top"
    role="tooltip"
    :hover-delay="500"
    class="shrink-0 items-center"
    @click.capture="$slots.reference && popover?.close()"
  >
    <template #reference="{ open }">
      <slot name="reference" :label="label">
        <button
          type="button"
          class="inline-flex cursor-help items-center justify-center focus-visible:outline-2 focus-visible:outline-z-control-outline"
          v-bind="$attrs"
          :aria-label="label"
          :aria-expanded="open"
        >
          <slot />
        </button>
      </slot>
    </template>
    <div class="max-w-64 px-2.5 py-1.5 text-z-xs font-medium text-z-text">
      {{ label }}
    </div>
  </ZPopover>
</template>
