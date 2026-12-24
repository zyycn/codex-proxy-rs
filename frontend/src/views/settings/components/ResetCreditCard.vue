<script setup lang="ts">
import type { ResetCreditMode } from '../composables/useSettingsForm'
import { ZCard, ZFormItem, ZIconButton, ZInput, ZPopover, ZSegmented } from '@codex-proxy/ui'

import { CircleAlert } from '@lucide/vue'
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
    help: t('settings.quotaReset.expiryModeHelp'),
  },
  {
    value: 'weekly',
    label: t('settings.quotaReset.weeklyMode'),
    help: t('settings.quotaReset.weeklyModeHelp'),
  },
  {
    value: 'combined',
    label: t('settings.quotaReset.combinedMode'),
    help: t('settings.quotaReset.combinedModeHelp'),
  },
])
</script>

<template>
  <ZCard id="reset-credits" :header="t('settings.quotaReset.title')" :description="t('settings.quotaReset.enableHelp')" class="@container">
    <template #actions>
      <div class="flex min-w-0 items-center gap-1">
        <ZPopover :trigger="['hover', 'click']" placement="bottom-end">
          <template #reference="{ open }">
            <ZIconButton link :aria-label="t('settings.quotaReset.timingHelp')" :aria-expanded="open" class="size-6!">
              <CircleAlert class="size-3.5" aria-hidden="true" />
            </ZIconButton>
          </template>
          <dl class="max-w-80 space-y-2 px-3 py-2 text-z-sm leading-relaxed text-z-text-secondary">
            <div v-for="item in modes" :key="item.value">
              <dt class="font-medium text-z-text-primary">
                {{ item.label }}
              </dt>
              <dd>{{ item.help }}</dd>
            </div>
          </dl>
        </ZPopover>
        <ZSegmented
          v-model="mode"
          size="small"
          :options="modes"
          :aria-label="t('settings.quotaReset.timing')"
        />
      </div>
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
