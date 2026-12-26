import type { TableColumn } from '@codex-proxy/ui'
import type { UsageListRecord } from '@/api'
import { defineTableColumns } from '@codex-proxy/ui'
import { computed } from 'vue'
import { t } from '@/i18n'
import { formatProviderLabel } from '@/providers/catalog'
import { actionColumn } from '@/utils/table'

export const usageDataColumns = computed(() => ([
  {
    key: 'model',
    label: t('usage.fields.model'),
    kind: 'custom',
    size: '2xl',
    minWidth: 96,
  },
  {
    key: 'reasoningEffort',
    label: t('usage.fields.reasoningEffort'),
    kind: 'status',
    align: 'left',
    size: 'md',
    minWidth: 88,
  },
  {
    key: 'route',
    label: t('usage.fields.endpoint'),
    kind: 'mono',
    width: 208,
    minWidth: 96,
  },
  {
    key: 'transport',
    label: t('usage.fields.transport'),
    kind: 'status',
    size: 'lg',
    minWidth: 104,
    fixedWidth: true,
  },
  {
    key: 'tokenDetails',
    label: 'TOKEN',
    kind: 'numeric',
    size: 'xl',
    minWidth: 160,
  },
  {
    key: 'billing',
    label: t('usage.fields.cost'),
    kind: 'numeric',
    size: 'xl',
    minWidth: 144,
  },
  {
    key: 'latency',
    label: t('usage.fields.latency'),
    kind: 'numeric',
    size: 'xl',
    minWidth: 144,
  },
  {
    key: 'performance',
    label: t('usage.outputThroughput'),
    kind: 'numeric',
    size: 'lg',
    minWidth: 120,
  },
  {
    key: 'createdAtDisplay',
    label: t('usage.fields.time'),
    kind: 'datetime',
    width: 128,
    minWidth: 96,
  },
  {
    key: 'clientIp',
    label: 'IP',
    kind: 'custom',
    size: '3xl',
    minWidth: 96,
  },
  {
    key: 'userAgent',
    label: 'User-Agent',
    kind: 'custom',
    size: '4xl',
    minWidth: 144,
  },
] satisfies TableColumn[]))

export const usageRecordColumns = computed(() => (defineTableColumns<UsageListRecord>([
  {
    key: 'clientApiKeyName',
    label: t('usage.fields.keyName'),
    kind: 'identity',
    size: 'xl',
  },
  {
    key: 'accountEmail',
    hideable: false,
    label: t('accounts.account'),
    kind: 'identity',
    size: '2xl',
  },
  {
    key: 'accountPlanType',
    label: t('usage.fields.subscription'),
    kind: 'status',
    fixedWidth: true,
  },
  {
    key: 'provider',
    label: t('usage.fields.platformType'),
    kind: 'status',
    size: 'md',
    fixedWidth: true,
    formatter: (value: unknown) => formatProviderLabel(typeof value === 'string'
      ? value
      : null),
  },
  {
    key: 'requestBodyBytes',
    label: t('usage.fields.requestBodySize'),
    kind: 'numeric',
    minWidth: 120,
  },
  ...usageDataColumns.value,
  {
    ...actionColumn(1),
    hideable: false,
  },
])))
