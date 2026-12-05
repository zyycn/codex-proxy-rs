<script setup lang="ts">
import { ZIconButton, ZPopover } from '@codex-proxy/ui'
import { CircleAlert } from '@lucide/vue'
import { useMediaQuery } from '@vueuse/core'

defineProps<{ label: string, content?: string, wide?: boolean }>()

const visible = defineModel<boolean>({ default: false })
const canHover = useMediaQuery('(hover: hover)')
</script>

<template>
  <ZPopover v-model="visible" class="h-4 items-center" :trigger="canHover ? 'hover-click' : 'click'" placement="top-start" :hover-delay="240">
    <template #reference="{ open }">
      <ZIconButton variant="link" size="small" class="size-6!" :aria-label="label" :aria-expanded="open" aria-haspopup="dialog">
        <CircleAlert class="size-3" aria-hidden="true" />
      </ZIconButton>
    </template>
    <section
      role="dialog"
      :aria-label="label"
      class="text-z-xs leading-relaxed text-z-text-secondary"
      :class="wide ? 'max-h-[min(32rem,65dvh)] w-104 max-w-[calc(100vw-2rem)] overflow-y-auto overscroll-contain p-4' : 'max-w-72 p-3'"
    >
      <slot>{{ content }}</slot>
    </section>
  </ZPopover>
</template>
