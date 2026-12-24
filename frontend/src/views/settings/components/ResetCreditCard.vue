<script setup lang="ts">
import type { ResetCreditMode } from '../composables/useSettingsForm'
import { ZCard, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const leadMinutes = defineModel<string>({ required: true })
const mode = defineModel<ResetCreditMode>('mode', { required: true })
const maxWeeklyRemainingPercent = defineModel<string>('maxWeeklyRemainingPercent', { required: true })
const modes = computed(() => [
  {
    value: 'expiry',
    label: t('settings.quotaReset.expiryMode'),
  },
  {
    value: 'weekly',
    label: t('settings.quotaReset.weeklyMode'),
  },
  {
    value: 'combined',
    label: t('settings.quotaReset.combinedMode'),
  },
])
</script>

<template>
  <ZCard id="reset-credits" :header="t('settings.quotaReset.title')" :description="t('settings.quotaReset.enableHelp')" class="@container">
    <template #actions>
      <ZSegmented
        v-model="mode"
        size="small"
        :options="modes"
        :aria-label="t('settings.quotaReset.timing')"
      />
    </template>
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-end">
      <ZFormItem v-if="mode !== 'weekly'" :show-message="Boolean(leadMinutes.trim())" prop="resetCreditLeadMinutes" :label="t('settings.advanceUsageTimeMinutes')" :description="mode === 'combined' ? t('settings.quotaReset.combinedHelp') : t('settings.quotaReset.description')">
        <ZInput v-model="leadMinutes" type="number" v-bind="settingsLimits.resetCreditLeadMinutes" step="1" :aria-label="t('settings.units.withUnit', { label: t('settings.resetCardAdvanceTime'), unit: t('settings.units.minutes') })">
          <template #suffix>
            {{ t('settings.units.minutes') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem class="only:col-span-full" prop="resetCreditMaxWeeklyRemainingPercent" :label="t('settings.remainingWeeklyQuotaLimit')" :description="mode !== 'expiry' ? t('settings.quotaReset.earlyThresholdHelp') : t('settings.quotaReset.thresholdHelp')">
        <ZInput v-model="maxWeeklyRemainingPercent" type="number" v-bind="settingsLimits.resetCreditMaxWeeklyRemainingPercent" step="1" :placeholder="mode !== 'expiry' ? '0' : t('common.values.unlimited')" :aria-label="t('settings.units.withUnit', { label: t('settings.quotaReset.weeklyQuotaLimit'), unit: '%' })">
          <template #suffix>
            %
          </template>
        </ZInput>
      </ZFormItem>
    </div>
  </ZCard>
</template>
