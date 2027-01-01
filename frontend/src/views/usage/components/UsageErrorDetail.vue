<script setup lang="ts">
import type { UsageRecordDetail } from '@/api'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { usageAccountText, usageModelDisplay, usageTransportType } from '@/components/usage-records-table/presenter'
import UsageDetailDiagnostics from './UsageDetailDiagnostics.vue'
import UsageDetailFieldGrid from './UsageDetailFieldGrid.vue'
import UsageErrorDiagnosis from './UsageErrorDiagnosis.vue'

const props = defineProps<{ record: UsageRecordDetail }>()

const { t } = useI18n({ useScope: 'global' })

const panelClass = 'min-w-0 rounded-z-card bg-z-fill-quaternary px-4 py-3.5'
const panelTitleClass = 'm-0 text-z-sm leading-none font-heavy text-z-text-secondary'

const contextItems = computed(() => [
  {
    label: t('accounts.account'),
    value: usageAccountText(props.record),
    mono: true,
    fullWidth: true,
    wrap: true,
  },
  {
    label: t('usage.fields.time'),
    value: props.record.createdAtDisplay,
    mono: true,
  },
  {
    label: t('usage.latency.totalLatency'),
    value: props.record.latencyMsDisplay,
    mono: true,
  },
  {
    label: t('usage.error.platform'),
    value: props.record.provider,
    mono: true,
  },
  {
    label: t('usage.fields.endpoint'),
    value: props.record.route,
    mono: true,
  },
  {
    label: t('usage.error.requestModel'),
    value: props.record
      ? usageModelDisplay(props.record).primary
      : null,
    mono: true,
  },
  {
    label: t('usage.error.upstreamModel'),
    value: props.record.upstreamModel,
    mono: true,
  },
  {
    label: t('usage.error.clientTransfer'),
    value: usageTransportType(props.record.clientTransport),
    mono: true,
  },
  {
    label: t('usage.error.upstreamTransport'),
    value: usageTransportType(props.record.upstreamTransport),
    mono: true,
  },
])
const identifierItems = computed(() => [
  {
    label: t('usage.error.requestId'),
    value: props.record.requestId,
    mono: true,
    fullWidth: true,
    wrap: true,
  },
  ...(props.record.upstreamRequestId
    ? [
        {
          label: t('usage.error.upstreamRequestId'),
          value: props.record.upstreamRequestId,
          mono: true,
          fullWidth: true,
          wrap: true,
        },
      ]
    : []),
  {
    label: t('usage.error.responseId'),
    value: props.record.responseId,
    mono: true,
    fullWidth: true,
    wrap: true,
  },
  {
    label: t('usage.error.clientKeyId'),
    value: props.record.clientApiKeyId,
    mono: true,
    fullWidth: true,
    wrap: true,
  },
])
</script>

<template>
  <div class="grid min-w-0 gap-3">
    <UsageErrorDiagnosis :record="record" />

    <section class="grid min-w-0 gap-3 lg:grid-cols-2">
      <section :class="panelClass">
        <h3 :class="panelTitleClass">
          {{ t('usage.error.requestContext') }}
        </h3>
        <UsageDetailFieldGrid :items="contextItems" />
      </section>
      <section :class="panelClass">
        <h3 :class="panelTitleClass">
          {{ t('usage.error.errorLocation') }}
        </h3>
        <UsageDetailFieldGrid :items="identifierItems" />
      </section>
    </section>

    <UsageDetailDiagnostics :key="record.id" :record="record" />
  </div>
</template>
