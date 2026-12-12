<script setup lang="ts">
import { ZCard, ZFormItem, ZInput } from '@codex-proxy/ui'

import { Timer, Zap } from '@lucide/vue'
import { useI18n } from 'vue-i18n'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const refreshMarginSeconds = defineModel<string>('refreshMarginSeconds', { required: true })
const refreshConcurrency = defineModel<string>('refreshConcurrency', { required: true })
</script>

<template>
  <ZCard :header="t('settings.tokenRefresh.title')" :description="t('settings.tokenRefresh.description')" class="@container">
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-end">
      <ZFormItem :show-message="Boolean(refreshMarginSeconds.trim())" prop="refreshMarginSeconds" :label="t('settings.tokenRefresh.leadTimeLabel')" :description="t('settings.tokenRefresh.leadTimeHelp')">
        <ZInput v-model="refreshMarginSeconds" v-bind="settingsLimits.refreshMarginSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.tokenRefresh.leadTimeLabel') })" type="number">
          <template #prefix>
            <Timer class="size-4" />
          </template>
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem :show-message="Boolean(refreshConcurrency.trim())" prop="refreshConcurrency" :label="t('settings.tokenRefresh.concurrencyLabel')" :description="t('settings.tokenRefresh.concurrencyHelp')">
        <ZInput v-model="refreshConcurrency" v-bind="settingsLimits.refreshConcurrency" :aria-label="t('settings.tokenRefresh.concurrencyLabel')" type="number">
          <template #prefix>
            <Zap class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>
    </div>
  </ZCard>
</template>
