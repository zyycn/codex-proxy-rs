<script setup lang="ts">
import { ZButton, ZIconButton, ZPopover } from '@codex-proxy/ui'
import { CircleHelp, Info, TriangleAlert } from '@lucide/vue'
import { shallowRef, useId } from 'vue'

defineProps<{ label: string, tone?: 'warning' | 'error', showLabel?: boolean }>()

const open = shallowRef(false)
const descriptionId = useId()

function handleKeydown(event: KeyboardEvent) {
  if (event.key !== 'Escape' || !open.value)
    return
  // 先关闭说明，避免一次按键连带关闭正在编辑的配置弹窗。
  event.preventDefault()
  event.stopPropagation()
  open.value = false
}
</script>

<template>
  <ZPopover v-model="open" :trigger="['hover', 'click']" placement="top-start" :show-after="240" class="shrink-0 items-center" :class="{ 'h-4': !showLabel }">
    <template #reference>
      <ZButton
        v-if="showLabel"
        link
        size="small"
        icon-position="right"
        :aria-expanded="open"
        :aria-describedby="open ? descriptionId : undefined"
        @keydown="handleKeydown"
      >
        {{ label }}
        <template #icon>
          <CircleHelp class="size-3" aria-hidden="true" />
        </template>
      </ZButton>
      <ZIconButton
        v-else
        link
        :aria-label="label"
        size="small"
        class="size-5!"
        :aria-expanded="open"
        :aria-describedby="open ? descriptionId : undefined"
        @keydown="handleKeydown"
      >
        <TriangleAlert v-if="tone" class="size-4" :class="tone === 'error' ? 'text-z-error-text' : 'text-z-warning'" />
        <Info v-else class="size-3.5" />
      </ZIconButton>
    </template>
    <div :id="descriptionId" role="tooltip" class="grid gap-2 text-z-xs leading-relaxed wrap-break-word text-z-text-secondary" :class="showLabel ? 'w-72 max-w-[calc(100vw-2rem)] p-4' : 'max-w-80 p-3'">
      <slot />
    </div>
  </ZPopover>
</template>
