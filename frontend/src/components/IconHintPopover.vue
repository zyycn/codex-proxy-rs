<script setup lang="ts">
import type { PopoverPlacement } from '@codex-proxy/ui'
import { ZTooltip } from '@codex-proxy/ui'
import { useTemplateRef } from 'vue'

defineOptions({ inheritAttrs: false })
withDefaults(defineProps<{
  label: string
  disabled?: boolean
  placement?: PopoverPlacement
}>(), {
  placement: 'top',
})

const popover = useTemplateRef('popover')
</script>

<template>
  <span v-if="disabled" v-bind="$attrs"><slot /></span>
  <ZTooltip
    v-else
    ref="popover"
    :trigger="$slots.reference ? 'hover' : ['hover', 'click']"
    :placement="placement" effect="light" :offset="6"
    :show-after="500"
    :content="label"
    popper-class="max-w-64! font-medium"
    class="shrink-0 items-center"
    @click.capture="$slots.reference && popover?.hide()"
  >
    <slot name="reference" :label="label">
      <button
        type="button"
        class="inline-flex cursor-help items-center justify-center focus-visible:outline-2 focus-visible:outline-z-control-outline"
        v-bind="$attrs"
        :aria-label="label"
      >
        <slot />
      </button>
    </slot>
  </ZTooltip>
</template>
