<script setup lang="ts">
import { ZMenuItem, ZTooltip } from '@codex-proxy/ui'

defineProps<{
  disabled?: boolean
  disabledReason?: string
  loading?: boolean
}>()

const emit = defineEmits<{ click: [] }>()
</script>

<template>
  <!-- 禁用按钮不接收点击，外层提供悬停和触屏提示 -->
  <ZTooltip
    class="flex! w-full" :class="{ 'cursor-not-allowed': disabledReason }"
    :disabled="!disabledReason" :content="disabledReason" placement="left"
    :show-after="240" :hide-after="80" popper-class="max-w-[min(16rem,40vw)]!"
  >
    <ZMenuItem
      :disabled="disabled || !!disabledReason" :loading="loading" :aria-description="disabledReason"
      :class="{ 'pointer-events-none': disabledReason }" @click.stop="emit('click')"
    >
      <template #icon>
        <slot name="icon" />
      </template>
      <slot />
    </ZMenuItem>
  </ZTooltip>
</template>
