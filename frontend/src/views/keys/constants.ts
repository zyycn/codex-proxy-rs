import type { ApiKey } from '@/api'
import { defineTableColumns } from '@codex-proxy/ui'
import { computed } from 'vue'

import { t } from '@/i18n'
import { actionColumn } from '@/utils/table'

export const apiKeyColumns = computed(() => (defineTableColumns<ApiKey>([
  {
    key: 'selection',
    type: 'selection',
    reserveSelection: true,
    label: t('keys.page.selectCurrentPageKey'),
    formatter: () => t('keys.page.selectKey'),
  },
  {
    key: 'identity',
    label: t('common.fields.name'),
    kind: 'identity',
    size: 'xl',
    sortable: 'name',
  },
  {
    key: 'prefix',
    label: t('keys.fields.keyPrefix'),
    kind: 'mono',
    size: 'xl',
  },
  {
    key: 'enabled',
    label: t('common.fields.status'),
    kind: 'status',
    sortable: true,
  },
  {
    key: 'scope',
    label: t('groups.group'),
    kind: 'status',
    size: 'lg',
  },
  {
    key: 'budget',
    label: t('keys.fields.quotaUsage'),
    kind: 'text',
    size: 'xl',
  },
  {
    key: 'limits',
    label: t('keys.fields.requestLimits'),
    kind: 'text',
    size: 'lg',
  },
  {
    key: 'createdAtDisplay',
    label: t('common.fields.createdAt'),
    kind: 'datetime',
    sortable: 'createdAt',
  },
  {
    key: 'lastUsedAt',
    label: t('keys.fields.lastUsed'),
    kind: 'datetime',
    size: 'md',
    sortable: true,
    emptyText: '',
  },
  actionColumn(3),
])))
