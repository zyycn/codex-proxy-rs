<script setup lang="ts">
import { ZPopover, ZScrollbar } from '@codex-proxy/ui'

import { useEventListener } from '@vueuse/core'

import { computed, shallowRef, useId, useTemplateRef, watch } from 'vue'

const props = defineProps<{
  text: string
  label: string
}>()

const detailId = `account-secondary-${useId()}`
const textRef = useTemplateRef<HTMLSpanElement>('textElement')
const open = shallowRef(false)
const viewportTarget = computed(() => open.value ? window : null)

function updateOpen(nextOpen: boolean) {
  const text = textRef.value
  // 在实际打开前按需测量，悬停、点击和键盘入口共用同一道溢出检查。
  open.value = nextOpen && Boolean(text && text.scrollWidth > text.clientWidth)
}

function recheckOpen() {
  if (open.value)
    updateOpen(true)
}

useEventListener(viewportTarget, 'resize', recheckOpen)
watch(() => props.text, recheckOpen, { flush: 'post' })
</script>

<template>
  <ZPopover
    :model-value="open"
    class="min-w-0 max-w-full"
    :trigger="['hover', 'click']"
    placement="right"
    :offset="12"
    :show-after="240"
    @update:model-value="updateOpen"
  >
    <template #reference>
      <button
        type="button"
        class="inline-flex min-w-0 max-w-full cursor-default touch-manipulation items-center rounded-z-sm border-0 bg-transparent p-0 text-left font-emphasis outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
        :aria-label="label"
        aria-haspopup="dialog"
        :aria-expanded="open"
        :aria-controls="open ? detailId : undefined"
      >
        <span ref="textElement" class="min-w-0 truncate">{{ text }}</span>
      </button>
    </template>

    <section :id="detailId" class="w-max max-w-[min(20rem,calc(100vw-1rem))] overflow-hidden rounded-z-lg" role="dialog" :aria-label="label">
      <ZScrollbar max-height="min(240px, calc(100dvh - 2rem))">
        <div class="px-3 py-2.5 text-z-sm leading-5 whitespace-pre-wrap text-z-text select-text wrap-anywhere">
          {{ text }}
        </div>
      </ZScrollbar>
    </section>
  </ZPopover>
</template>
