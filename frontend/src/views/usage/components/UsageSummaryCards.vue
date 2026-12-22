<script setup lang="ts">
import type { getUsageRecordSummary } from '@/api'

import { Activity, Database, FileText, Timer } from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import SummaryCard from '@/components/SummaryCard.vue'

const props = defineProps<{
  summary: Omit<Awaited<ReturnType<typeof getUsageRecordSummary>>, 'analytics'> | null
  error?: string
}>()

const { t } = useI18n({ useScope: 'global' })

const averageLatency = computed(() => {
  const raw = props.summary?.averageLatencyMsValue
  const value = raw == null || !Number.isFinite(raw) || raw < 0
    ? 0
    : raw
  if (value < 1_000) {
    return {
      value: String(Math.round(value)),
      unit: 'ms',
    }
  }
  if (value < 60_000) {
    return {
      value: (value / 1_000).toFixed(2),
      unit: 's',
    }
  }
  if (value < 3_600_000) {
    return {
      value: (value / 60_000).toFixed(1),
      unit: 'min',
    }
  }
  return {
    value: (value / 3_600_000).toFixed(1),
    unit: 'h',
  }
})

const items = computed(() => [
  {
    key: 'requests',
    label: t('usage.successfulRequest'),
    icon: Activity,
    value: props.summary?.totalRequests ?? '0',
    detail: t('usage.withinFilterRange'),
    tone: 'info',
  },
  {
    key: 'tokens',
    label: t('usage.tokens.totalTokens'),
    icon: FileText,
    value: props.summary?.totalTokens ?? '0',
    detail: t('usage.inputOutput', { inputTokens: props.summary?.inputTokens ?? '0', outputTokens: props.summary?.outputTokens ?? '0' }),
    tone: 'success',
  },
  {
    key: 'cached',
    label: t('usage.cachedTokens'),
    icon: Database,
    value: props.summary?.cachedInputTokens ?? '0',
    detail: t('usage.cacheReadHit'),
    tone: 'warning',
  },
  {
    key: 'latency',
    label: t('usage.averageTimeTaken'),
    icon: Timer,
    value: averageLatency.value.value,
    unit: averageLatency.value.unit,
    detail: t('usage.successfulRequestAverage'),
    tone: 'normal',
  },
] as const)
</script>

<template>
  <section class="metric-grid" :aria-label="t('usage.usageOverview')">
    <SummaryCard v-for="{ key, detail, ...item } in items" :key="key" v-bind="item" :detail="error || detail" />
  </section>
</template>
