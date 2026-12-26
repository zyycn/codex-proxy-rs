<script setup lang="ts">
import { ZIconButton, ZTooltip } from '@codex-proxy/ui'
import { RefreshCw } from '@lucide/vue'
import { useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useRefreshSpin } from '@/composables/useRefreshSpin'

defineProps<{
  disabled: boolean
  refresh: () => Promise<unknown>
}>()

const { t } = useI18n({ useScope: 'global' })
const { loading, run } = useAsyncAction()
const spinning = useRefreshSpin(loading, useTemplateRef('refreshIcon'))
</script>

<template>
  <ZTooltip v-slot="{ close }" placement="top" effect="light" :offset="6" :show-after="400" :content="t('common.actions.refresh')">
    <ZIconButton plain :aria-label="t('common.actions.refresh')" :loading="spinning" :disabled="disabled" @click="close(); run(refresh)">
      <template #loading>
        <span ref="refreshIcon" class="inline-flex motion-safe:animate-spin">
          <RefreshCw class="size-4.5" aria-hidden="true" />
        </span>
      </template>
      <RefreshCw class="size-4.5" aria-hidden="true" />
    </ZIconButton>
  </ZTooltip>
</template>
