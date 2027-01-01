<script setup lang="ts">
import type { UsageAttempt } from '@/api'
import { defineTableColumns, ZTable } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { usageDisplayOutcome, usageSendStateText } from '@/components/usage-records-table/errors'
import { usageTransportType } from '@/components/usage-records-table/presenter'
import UsageAccountCell from '@/components/usage-records-table/UsageAccountCell.vue'
import { formatDuration } from '@/utils/format'
import { useDetailRowExpansion } from '../composables/useDetailRowExpansion'
import { attemptOutcomeClass, attemptOutcomeText } from '../utils/detail'
import UsageDetailDisclosure from './UsageDetailDisclosure.vue'
import UsageDetailExpandButton from './UsageDetailExpandButton.vue'
import UsageDetailFieldGrid from './UsageDetailFieldGrid.vue'
import UsageStatusCodeBadge from './UsageStatusCodeBadge.vue'

const props = defineProps<{ attempts: UsageAttempt[], complete: boolean }>()
const { t } = useI18n({ useScope: 'global' })
const { expanded, toggleRow } = useDetailRowExpansion()
const rows = computed(() => props.attempts.map(attempt => ({
  ...attempt,
  outcome: usageDisplayOutcome(attempt.outcome, attempt.providerErrorCode, attempt.failureClass),
})))
const last = computed(() => rows.value.at(-1))

const columns = computed(() => defineTableColumns<UsageAttempt>([
  { key: 'expander', kind: 'expander' },
  {
    key: 'attemptIndex',
    label: t('usage.request.serialNumber'),
    kind: 'index',
  },
  {
    key: 'outcome',
    label: t('usage.request.result'),
    kind: 'status',
    size: 'sm',
  },
  {
    key: 'provider',
    label: t('usage.error.platform'),
    kind: 'meta',
    size: 'sm',
  },
  {
    key: 'model',
    label: t('usage.fields.model'),
    kind: 'mono',
    size: 'lg',
  },
  {
    key: 'transport',
    label: t('usage.diagnostics.transport'),
    kind: 'status',
    size: 'md',
    formatter: (_, row) => usageTransportType(row.transport),
  },
  {
    key: 'statusCode',
    label: t('common.fields.status'),
    kind: 'status',
    size: 'sm',
  },
  {
    key: 'accountName',
    label: t('accounts.account'),
    kind: 'mono',
    size: 'xl',
  },
  {
    key: 'latencyMs',
    label: t('usage.error.duration'),
    kind: 'numeric',
    size: 'sm',
  },
]))

function attemptDetails(attempt: UsageAttempt) {
  const items = [
    {
      label: t('usage.error.triggerMode'),
      value: attempt.trigger,
      mono: true,
      wrap: true,
    },
    {
      label: t('usage.error.sendStatus'),
      value: usageSendStateText(attempt.sendState),
    },
    {
      label: t('usage.error.clientResponse'),
      value: attempt.downstreamCommitted == null
        ? t('usage.error.responseNotRecorded')
        : attempt.downstreamCommitted
          ? t('usage.error.responseStarted')
          : t('usage.error.responseNotStarted'),
    },
  ]
  if (attempt.failureClass) {
    items.push({
      label: t('usage.error.failureClassification'),
      value: attempt.failureClass,
      mono: true,
      wrap: true,
    })
  }
  if (attempt.providerErrorCode && attempt.providerErrorCode !== attempt.failureClass) {
    items.push({
      label: t('usage.error.errorCode'),
      value: attempt.providerErrorCode,
      mono: true,
      wrap: true,
    })
  }
  return items
}
</script>

<template>
  <UsageDetailDisclosure
    v-if="attempts.length || !complete"
    :title="t('usage.error.attempts')"
  >
    <template #summary>
      <span class="text-z-xs tabular-nums">{{ attempts.length }}</span>
      <span v-if="!complete" class="ml-auto truncate text-z-xs text-z-warning-text">
        {{ t('usage.request.incompleteDetails') }}
      </span>
      <template v-else-if="last">
        <span class="ml-auto flex min-w-0 items-center gap-2 text-z-xs">
          <span v-if="attempts.length > 1" class="hidden shrink-0 sm:inline">{{ t('usage.error.attempt', { index: last.attemptIndex }) }}</span>
          <span class="truncate font-bold" :class="attemptOutcomeClass(last.outcome)">
            {{ attemptOutcomeText(last.outcome) }}
          </span>
          <span v-if="last.providerErrorCode || last.failureClass" class="hidden truncate font-mono sm:block">
            {{ last.providerErrorCode || last.failureClass }}
          </span>
          <span v-if="last.latencyMs != null" class="shrink-0 font-mono tabular-nums">{{ formatDuration(last.latencyMs) }}</span>
        </span>
      </template>
    </template>
    <p v-if="!complete" class="mt-0 mb-2 text-z-sm text-z-text-secondary">
      {{ t('usage.error.attemptRecordMayBeIncomplete') }}
    </p>
    <ZTable
      v-if="rows.length"
      class="h-auto! min-w-0 tabular-nums"
      size="small"
      row-key="id"
      row-class-name="cursor-pointer"
      :aria-label="t('usage.error.attempts')"
      :columns="columns"
      :data="rows"
      :stripe="false"
      :expanded-row-keys="expanded"
      @row-click="toggleRow($event.id)"
    >
      <template #expander="{ row }">
        <UsageDetailExpandButton
          :name="t('usage.error.attempt', { index: row.attemptIndex })"
          :expanded="expanded.includes(row.id)"
          @toggle="toggleRow(row.id)"
        />
      </template>
      <template #outcome="{ row }">
        <span :class="attemptOutcomeClass(row.outcome)">
          {{ attemptOutcomeText(row.outcome) }}
        </span>
      </template>
      <template #statusCode="{ row }">
        <UsageStatusCodeBadge :status-code="row.statusCode" />
      </template>
      <template #accountName="{ row }">
        <UsageAccountCell :record="row" />
      </template>
      <template #latencyMs="{ row }">
        <span class="font-mono font-bold tabular-nums text-z-text">
          {{ formatDuration(row.latencyMs) }}
        </span>
      </template>
      <template #expanded="{ row }">
        <div class="min-w-0 px-4 pt-px pb-3.5">
          <UsageDetailFieldGrid :items="attemptDetails(row)" />
        </div>
      </template>
    </ZTable>
    <p v-else class="m-0 text-z-sm text-z-text-secondary">
      {{ t('usage.error.noAttempts') }}
    </p>
  </UsageDetailDisclosure>
</template>
