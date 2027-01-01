<script setup lang="ts">
import type { PopoverPlacement } from '@codex-proxy/ui'
import { ZIconButton, ZPopover } from '@codex-proxy/ui'
import { CircleAlert, CircleHelp } from '@lucide/vue'
import { useMediaQuery } from '@vueuse/core'

defineProps<{
  label: string
  content?: string
  icon?: 'alert' | 'question'
  wide?: boolean
  compact?: boolean
  placement?: PopoverPlacement
  showAfter?: number
}>()

const visible = defineModel<boolean>({ default: false })
const canHover = useMediaQuery('(hover: hover)')
// 保持触发方式稳定，避免父级重渲染时重置浮层的延迟关闭计时器
const hoverTriggers = ['hover', 'click'] as const
</script>

<template>
  <ZPopover
    v-model="visible"
    class="h-4 items-center"
    :trigger="canHover ? hoverTriggers : 'click'"
    :placement="placement ?? 'top-start'"
    :show-after="showAfter ?? 240"
  >
    <template #reference="{ open }">
      <ZIconButton
        link
        size="small"
        :class="compact ? 'relative size-4! pointer-coarse:after:absolute pointer-coarse:after:-inset-1' : 'size-6!'"
        :aria-label="label"
        :aria-expanded="open"
        aria-haspopup="dialog"
      >
        <component :is="icon === 'question' ? CircleHelp : CircleAlert" class="size-3" aria-hidden="true" />
      </ZIconButton>
    </template>
    <section
      role="dialog"
      :aria-label="label"
      class="text-z-xs leading-relaxed text-z-text-secondary"
      :class="wide ? 'max-h-[min(32rem,65dvh)] w-104 max-w-[calc(100vw-2rem)] overflow-y-auto overscroll-contain p-4' : 'max-w-72 p-3'"
    >
      <slot>
        <span class="whitespace-pre-line">{{ content }}</span>
      </slot>
    </section>
  </ZPopover>
</template>
