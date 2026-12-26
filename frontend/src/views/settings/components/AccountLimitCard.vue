<script setup lang="ts">
import { ZCard, ZFormItem, ZInput } from '@codex-proxy/ui'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const maxConcurrentPerAccount = defineModel<string>('maxConcurrentPerAccount', { required: true })
const maxRpmPerAccount = defineModel<string>('maxRpmPerAccount', { required: true })
</script>

<template>
  <ZCard :header="t('settings.concurrency.limitsTitle')" :description="t('settings.concurrency.limitsDescription')">
    <div class="grid min-w-0 gap-5 @lg/settings:grid-cols-2 @min-[54rem]/settings:grid-cols-1 @min-[54rem]/settings:gap-y-8">
      <ZFormItem
        :show-message="Boolean(maxConcurrentPerAccount.trim())"
        prop="maxConcurrentPerAccount"
        :label="t('settings.concurrency.accountLimit.label')"
      >
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.accountLimit.label')" :content="t('settings.concurrency.accountLimit.help')" />
        </template>
        <ZInput
          v-model="maxConcurrentPerAccount"
          :aria-label="t('settings.concurrency.accountLimit.label')"
          type="number"
          v-bind="settingsLimits.maxConcurrentPerAccount"
          step="1"
        />
      </ZFormItem>
      <ZFormItem
        :show-message="Boolean(maxRpmPerAccount.trim())"
        prop="maxRpmPerAccount"
        :label="t('settings.concurrency.accountRpm.label')"
      >
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.accountRpm.label')" :content="t('settings.concurrency.accountRpm.help')" />
        </template>
        <ZInput
          v-model="maxRpmPerAccount"
          :aria-label="t('settings.units.withUnit', { label: t('settings.concurrency.accountRpm.label'), unit: t('common.units.requestsPerMinute') })"
          type="number"
          v-bind="settingsLimits.maxRpmPerAccount"
          step="1"
        />
      </ZFormItem>
    </div>
  </ZCard>
</template>
