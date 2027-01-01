<script setup lang="ts">
import type { UsagePluginCall, UsagePluginTrace } from '@/api'
import { defineTableColumns, ZTable, ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { usageTransportType } from '@/components/usage-records-table/presenter'
import { formatDuration, formatInteger, numberLocale } from '@/utils/format'
import { useDetailRowExpansion } from '../composables/useDetailRowExpansion'
import { attemptOutcomeClass } from '../utils/detail'
import UsageDetailDisclosure from './UsageDetailDisclosure.vue'
import UsageDetailExpandButton from './UsageDetailExpandButton.vue'
import UsageDetailFieldGrid from './UsageDetailFieldGrid.vue'

const props = defineProps<{ trace: UsagePluginTrace }>()

const { t } = useI18n({ useScope: 'global' })
// 摘要中的每个点对应一次调用，宿主选号只进入展开后的明细。
const calls = computed(() => props.trace.entries.filter(entry => entry.kind === 'call'))
const issues = computed(() => calls.value.filter(hasIssue).length)

function hasIssue(call: UsagePluginCall) {
  return (call.outcome !== 'ok' && call.outcome !== 'streaming')
    || (call.stream != null && call.stream.outcome !== 'ok')
    || call.policy?.decision === 'invalid'
    || call.middleware === 'invalid'
}

const strategies = computed(() => ({
  smart: t('settings.rotation.smartLabel'),
  sticky: t('settings.rotation.stickyLabel'),
  quota_reset_priority: t('settings.rotation.quotaResetLabel'),
  round_robin: t('settings.rotation.roundRobinLabel'),
}))

const decisionLabels = computed(() => ({
  unhandled: t('usage.pluginTrace.decision.unhandled'),
  route: t('usage.pluginTrace.decision.route'),
  reject: t('usage.pluginTrace.decision.reject'),
  pick: t('usage.pluginTrace.decision.pick'),
  delegate: t('usage.pluginTrace.decision.delegate'),
  stop: t('usage.pluginTrace.decision.stop'),
  retry: t('usage.pluginTrace.decision.retry'),
  pass_through: t('usage.pluginTrace.decision.pass_through'),
  empty: t('usage.pluginTrace.decision.empty'),
  map_stream: t('usage.pluginTrace.decision.map_stream'),
  respond: t('usage.pluginTrace.decision.respond'),
  prepared: t('usage.pluginTrace.decision.prepared'),
  invalid: t('usage.pluginTrace.decision.invalid'),
}))

const preferenceLabels = computed(() => ({
  hit: t('usage.pluginTrace.preference.hit'),
  missing: t('usage.pluginTrace.preference.missing'),
  overridden_by_policy: t('usage.pluginTrace.preference.overridden_by_policy'),
  blocked: t('usage.pluginTrace.preference.blocked'),
}))

function duration(us: number) {
  if (us < 1000)
    return `${formatInteger(us)} µs`
  if (us < 1000000)
    return `${(us / 1000).toLocaleString(numberLocale())} ms`
  return formatDuration(us / 1000)
}

function outcome(value: UsagePluginCall['outcome']) {
  if (value === 'ok') {
    return {
      label: t('common.status.success'),
      status: 'succeeded',
    }
  }
  if (value === 'cancelled') {
    return {
      label: t('usage.status.cancelled'),
      status: 'cancelled',
    }
  }
  if (value === 'streaming') {
    return {
      label: t('usage.pluginTrace.streaming'),
      status: 'streaming',
    }
  }
  return { label: `${t('common.status.failed')} · ${value}`, status: 'failed' }
}

function callRow(call: UsagePluginCall) {
  const decision = call.policy?.decision ?? call.middleware
  const result = outcome(call.outcome)
  const stream = call.stream && outcome(call.stream.outcome)
  const rules = [
    call.policy?.excluded != null && t('usage.pluginTrace.excluded', { count: call.policy.excluded }),
    call.policy?.delayed != null && t('usage.pluginTrace.delayed', { count: call.policy.delayed }),
    call.policy?.scored != null && t('usage.pluginTrace.scored', { count: call.policy.scored }),
  ].filter(Boolean)
  return {
    name: call.pluginId,
    action: decision
      ? decisionLabels.value[decision]
      : call.stage === 'upstream'
        ? t('plugins.fields.upstreamCall')
        : call.stage,
    result: stream
      ? stream.status === 'succeeded'
        ? t('usage.pluginTrace.streamComplete')
        : stream.status === 'cancelled'
          ? stream.label
          : t('usage.pluginTrace.streamFailed')
      : result.label,
    status: stream?.status ?? result.status,
    invalid: decision === 'invalid',
    items: [
      {
        label: t('usage.pluginTrace.stage'),
        value: call.stage,
      },
      { label: 'RPC', value: result.label },
      ...(stream
        ? [
            {
              label: t('usage.pluginTrace.streaming'),
              value: t('usage.pluginTrace.streamEnd', { result: stream.label }),
            },
          ]
        : []),
      ...(rules.length
        ? [
            {
              label: t('usage.pluginTrace.rules'),
              value: rules.join(' · '),
            },
          ]
        : []),
      ...metrics(call),
    ],
  }
}

type Entry = UsagePluginTrace['entries'][number]

function hostRow(entry: Exclude<Entry, { kind: 'call' }>) {
  if (entry.kind === 'selection') {
    const candidates = [
      t('usage.pluginTrace.candidates', { count: entry.candidateCount }),
      entry.preferredResult && preferenceLabels.value[entry.preferredResult],
      entry.smartScore != null && t('usage.pluginTrace.score', {
        score: entry.smartScore.toLocaleString(numberLocale(), { maximumSignificantDigits: 5 }),
      }),
    ].filter(Boolean)
    return {
      name: t('usage.pluginTrace.selection'),
      action: strategies.value[entry.strategy],
      result: entry.selectedAccountId ?? '—',
      items: [
        {
          label: t('usage.pluginTrace.candidateDetails'),
          value: candidates.join(' · '),
          fullWidth: true,
        },
      ],
    }
  }
  return {
    name: entry.accountId
      ? t('usage.pluginTrace.selected')
      : t('usage.pluginTrace.upstream'),
    action: entry.accountId
      ? `${entry.provider} · ${usageTransportType(entry.transport)}`
      : usageTransportType(entry.transport),
    result: entry.accountId ?? entry.provider,
    items: [
      {
        label: t('usage.error.platform'),
        value: entry.provider,
      },
      ...(entry.selectionMs != null
        ? [
            {
              label: t('usage.status.accountSelectionWaiting'),
              value: formatDuration(entry.selectionMs),
            },
          ]
        : []),
    ],
  }
}

const entries = computed(() => props.trace.entries.map(entry => ({
  sequence: entry.sequence,
  scope: entry.attemptIndex
    ? t('usage.error.attempt', { index: entry.attemptIndex })
    : t('usage.pluginTrace.request'),
  time: formatDuration(entry.elapsedMs),
  ...(entry.kind === 'call'
    ? {
        ...callRow(entry),
        duration: duration(entry.durationUs),
      }
    : {
        ...hostRow(entry),
        duration: null,
        invalid: false,
        status: null,
      }),
})))

type TraceRow = (typeof entries.value)[number]
const columns = computed(() => defineTableColumns<TraceRow>([
  { key: 'expander', kind: 'expander' },
  {
    key: 'time',
    label: t('usage.pluginTrace.time'),
    kind: 'meta',
    size: 'xl',
  },
  {
    key: 'name',
    label: t('usage.pluginTrace.actor'),
    kind: 'identity',
    size: '2xl',
  },
  {
    key: 'action',
    label: t('usage.pluginTrace.action'),
    kind: 'meta',
    size: 'lg',
  },
  {
    key: 'result',
    label: t('usage.request.result'),
    kind: 'text',
    size: 'lg',
  },
  {
    key: 'duration',
    label: t('usage.pluginTrace.firstResult'),
    kind: 'numeric',
    size: 'lg',
  },
]))

const { expanded, toggleRow } = useDetailRowExpansion()

function metrics(call: UsagePluginCall) {
  return [
    {
      label: t('usage.pluginTrace.instance'),
      value: call.instanceId,
    },
    {
      label: t('usage.pluginTrace.generation'),
      value: `${call.version} · #${call.generation}`,
    },
    {
      label: t('usage.pluginTrace.queue'),
      value: duration(call.queueUs),
    },
    {
      label: t('usage.pluginTrace.callbacks'),
      value: formatInteger(call.callbacks),
    },
    {
      label: t('usage.pluginTrace.callbackTime'),
      value: duration(call.callbackUs),
    },
    {
      label: t('usage.pluginTrace.next'),
      value: duration(call.nextUs),
    },
    {
      label: t('usage.pluginTrace.requestBytes'),
      value: `${formatInteger(call.requestBytes)} B`,
    },
    {
      label: t('usage.pluginTrace.responseBytes'),
      value: `${formatInteger(call.responseBytes)} B`,
    },
    ...(call.stream
      ? [
          {
            label: t('usage.pluginTrace.streamTime'),
            value: duration(call.stream.durationUs),
          },
          {
            label: t('usage.pluginTrace.streamBytes'),
            value: `${formatInteger(call.stream.responseBytes)} B`,
          },
        ]
      : []),
    {
      label: t('usage.pluginTrace.span'),
      value: call.spanId,
      fullWidth: true,
    },
  ].map(item => ({ ...item, mono: true, wrap: true }))
}
</script>

<template>
  <UsageDetailDisclosure :title="t('usage.pluginTrace.summary')">
    <template #summary>
      <span class="truncate text-z-xs tabular-nums">{{ t('usage.pluginTrace.calls', calls.length) }}</span>
      <span class="ml-auto flex shrink-0 items-center gap-2 text-z-xs">
        <span v-if="trace.truncated" class="text-z-warning-text">{{ t('usage.pluginTrace.partial') }}</span>
        <span v-if="issues" class="font-bold text-z-error-text">{{ t('usage.pluginTrace.issues', issues) }}</span>
        <span aria-hidden="true" class="hidden items-center sm:flex" :class="calls.length > 12 ? ['h-2 w-40 overflow-hidden rounded-full', { 'gap-px': calls.length <= 64 }] : 'gap-1'">
          <span
            v-for="entry in calls"
            :key="entry.spanId"
            :class="[
              calls.length > 12 ? 'h-full min-w-0 flex-1' : 'size-1.5 rounded-full',
              hasIssue(entry) ? 'bg-z-error' : 'bg-z-primary',
            ]"
          />
        </span>
      </span>
    </template>
    <p v-if="trace.truncated" class="mt-0 mb-2 text-z-xs text-z-text-secondary">
      {{ t('usage.pluginTrace.truncated') }}
    </p>
    <ZTable
      class="h-auto! min-w-0 tabular-nums"
      size="small"
      row-key="sequence"
      row-class-name="cursor-pointer"
      :aria-label="t('usage.pluginTrace.title')"
      :columns="columns"
      :data="entries"
      :stripe="false"
      :expanded-row-keys="expanded"
      @row-click="toggleRow($event.sequence)"
    >
      <template #expander="{ row }">
        <UsageDetailExpandButton
          :name="row.name"
          :expanded="expanded.includes(row.sequence)"
          @toggle="toggleRow(row.sequence)"
        />
      </template>
      <template #time="{ row }">
        <span class="mr-2">{{ row.scope }}</span>+{{ row.time }}
      </template>
      <template #name="{ row }">
        <span :class="row.duration ? 'font-mono font-bold' : 'font-emphasis text-z-text-secondary'">{{ row.name }}</span>
      </template>
      <template #action="{ row }">
        <span :class="{ 'text-z-error-text': row.invalid }">{{ row.action }}</span>
      </template>
      <template #result="{ row }">
        <ZTag v-if="row.status === 'failed'" type="danger" size="small">
          {{ row.result }}
        </ZTag>
        <span v-else :class="row.status ? attemptOutcomeClass(row.status) : 'font-mono'">{{ row.result }}</span>
      </template>
      <template #expanded="{ row }">
        <div class="min-w-0 px-4 pt-px pb-3.5">
          <UsageDetailFieldGrid :items="row.items" />
        </div>
      </template>
    </ZTable>
  </UsageDetailDisclosure>
</template>
