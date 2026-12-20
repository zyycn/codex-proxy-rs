<script setup lang="ts">
import { ZBadge } from '@codex-proxy/ui'
import { useId } from 'vue'
import { useI18n } from 'vue-i18n'

defineProps<{ count: number }>()
defineSlots<{ default: (props: { descriptionId: string }) => unknown }>()

const { t } = useI18n({ useScope: 'global' })
const descriptionId = useId()
</script>

<template>
  <ZBadge :value="count" type="primary" :offset="[-6, 4]">
    <slot :description-id="descriptionId" />
    <template #content>
      <span aria-hidden="true">{{ count }}</span>
      <span :id="descriptionId" class="sr-only" aria-live="polite">{{ t('common.batch.selected', { count }) }}</span>
    </template>
  </ZBadge>
</template>
