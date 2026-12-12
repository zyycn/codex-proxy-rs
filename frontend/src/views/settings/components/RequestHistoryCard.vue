<script setup lang="ts">
import { ZCard, ZFormItem, ZInput } from '@codex-proxy/ui'

import { useI18n } from 'vue-i18n'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const model = defineModel<string>({ required: true })
</script>

<template>
  <ZCard :header="t('settings.history.title')" :description="t('settings.history.description')">
    <div class="grid min-w-0 gap-4.5">
      <ZFormItem :show-message="Boolean(model.trim())" prop="usageRetentionDays" :label="t('settings.retentionDays')" :description="t('settings.history.retentionConstraints')">
        <ZInput v-model="model" :aria-label="t('settings.history.retentionDaysLabel')" type="number" v-bind="settingsLimits.usageRetentionDays" step="1" :placeholder="t('settings.enterDays')">
          <template #suffix>
            {{ t('settings.day') }}
          </template>
        </ZInput>
      </ZFormItem>
    </div>
  </ZCard>
</template>
