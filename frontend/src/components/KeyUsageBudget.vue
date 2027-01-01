<script setup lang="ts">
import type { KeyUsageBudget } from '@/api'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{ budget: KeyUsageBudget }>()
const { t } = useI18n({ useScope: 'global' })

function spendingLimit(limit: string) {
  return Number(limit) === 0
    ? t('usage.budget.noLimit')
    : `$${limit}`
}

const limits = computed(() => [
  {
    label: t('keys.editor.dailyLimit'),
    value: spendingLimit(props.budget.dailyLimitUsd),
  },
  {
    label: t('keys.editor.weeklyLimit'),
    value: spendingLimit(props.budget.weeklyLimitUsd),
  },
  {
    label: t('usage.budget.concurrencyLimit'),
    value: props.budget.maxConcurrency || '∞',
  },
  {
    label: t('usage.budget.requestsPerMinute'),
    value: props.budget.requestsPerMinute || '∞',
  },
])
</script>

<template>
  <dl class="m-0 grid flex-1 grid-cols-2 items-center gap-6">
    <div v-for="limit in limits" :key="limit.label" class="min-w-0">
      <dt class="text-z-sm text-z-text-secondary">
        {{ limit.label }}
      </dt>
      <dd class="mx-0 mt-3 mb-0 font-mono text-2xl font-bold wrap-anywhere tabular-nums text-z-text">
        {{ limit.value }}
      </dd>
    </div>
  </dl>
</template>
