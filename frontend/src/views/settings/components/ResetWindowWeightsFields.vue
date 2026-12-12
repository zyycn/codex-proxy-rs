<script setup lang="ts">
import type { ResetWindowWeights } from '@/api'
import { ZFormItem, ZInput } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { schedulingWeightRule } from '../utils/scheduling'

defineProps<{ submitted: boolean, help: string }>()
const model = defineModel<Record<keyof ResetWindowWeights, string>>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const weightRule = computed(() => schedulingWeightRule(t('settings.scheduling.enterValueFromToUpToOne')))
const periods = computed(() => [
  {
    key: 'fiveHour',
    label: t('settings.scheduling.fiveHour'),
  },
  {
    key: 'weekly',
    label: t('settings.scheduling.weekly'),
  },
  {
    key: 'monthly',
    label: t('settings.scheduling.monthly'),
  },
] as const)
</script>

<template>
  <section class="grid gap-3" :aria-label="t('settings.scheduling.windowMode')">
    <div class="flex items-center gap-1">
      <h3 class="m-0 text-z font-emphasis">
        {{ t('settings.scheduling.windowMode') }}
      </h3>
      <HelpPopover icon="question" :label="t('common.form.fieldHelp', { label: t('settings.scheduling.windowMode') })" :content="help" />
    </div>
    <div class="grid grid-cols-3 gap-3">
      <ZFormItem v-for="period in periods" :key="period.key" class="min-w-0" :label="period.label" :prop="`resetWindowWeights.${period.key}`" :rules="weightRule">
        <ZInput v-model="model[period.key]" type="number" min="0" max="10" step="0.1" :aria-label="period.label" :validate-event="submitted" />
      </ZFormItem>
    </div>
  </section>
</template>
