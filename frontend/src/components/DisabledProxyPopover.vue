<script setup lang="ts">
import { ZButton, ZIconButton, ZPopover, ZTag } from '@codex-proxy/ui'
import { Ban } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  name: string
  requestsBlocked: boolean
  endpoint?: string | null
  variant: 'tag' | 'badge' | 'icon'
}>()
const { t } = useI18n({ useScope: 'global' })
const label = computed(() => t('common.status.disabledName', { name: props.name }))
</script>

<template>
  <ZPopover :trigger="['hover', 'click']" placement="top" role="tooltip" :show-after="240">
    <template #reference="{ open, id }">
      <ZButton
        v-if="variant === 'tag'" link class="cursor-help!"
        :aria-label="label" :aria-expanded="open" :aria-describedby="open ? id : undefined"
      >
        <ZTag>{{ t('common.status.disabled') }}</ZTag>
      </ZButton>
      <ZIconButton
        v-else link size="small" class="cursor-help!"
        :class="variant === 'badge' ? 'size-4! rounded-full!' : 'size-7!'"
        :aria-label="label" :aria-expanded="open" :aria-describedby="open ? id : undefined"
      >
        <Ban :class="variant === 'badge' ? 'size-3 text-z-warning-text' : 'size-4 text-z-text-tertiary'" aria-hidden="true" />
      </ZIconButton>
    </template>
    <div class="grid max-w-[min(20rem,calc(100vw-2rem))] gap-1 px-3 py-2 text-z-xs wrap-anywhere text-z-text-secondary">
      <strong class="text-z-sm text-z-text">{{ label }}</strong>
      <span>{{ requestsBlocked ? t('proxies.policy.pauseAccounts') : t('proxies.policy.useDefault') }}</span>
      <span v-if="endpoint && endpoint !== name" class="font-mono">{{ endpoint }}</span>
    </div>
  </ZPopover>
</template>
