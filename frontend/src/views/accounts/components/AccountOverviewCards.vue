<script setup lang="ts">
import type { getAccounts } from '@/api'

import { AlertTriangle, Gauge, ShieldCheck, Users } from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import SummaryCard from '@/components/SummaryCard.vue'
import { formatInteger } from '@/utils/format'

const props = defineProps<{
  summary: Awaited<ReturnType<typeof getAccounts>>['summary']
}>()

const { t } = useI18n({ useScope: 'global' })

const overviewItems = computed(() => [
  {
    label: t('accounts.overview.totalAccounts'),
    value: formatInteger(props.summary.total),
    detail: t('accounts.overview.accountPoolSize'),
    tone: 'info',
    icon: Users,
  },
  {
    label: t('accounts.overview.availableAccounts'),
    value: formatInteger(props.summary.normal),
    detail: t('accounts.overview.availableHelp'),
    tone: 'success',
    icon: ShieldCheck,
  },
  {
    label: t('accounts.overview.quotaLimited'),
    value: formatInteger(props.summary.quotaPaused + (props.summary.quotaExhausted ?? 0) + (props.summary.rateLimited ?? 0)),
    detail: t('accounts.overview.waitingForQuota'),
    tone: 'warning',
    icon: Gauge,
  },
  {
    label: t('accounts.overview.pending'),
    value: formatInteger((props.summary.disabled ?? 0) + (props.summary.error ?? 0)),
    detail: t('accounts.overview.disabledError'),
    tone: 'danger',
    icon: AlertTriangle,
  },
] as const)
</script>

<template>
  <div class="metric-grid">
    <SummaryCard v-for="item in overviewItems" :key="item.label" v-bind="item" icon-position="right" />
  </div>
</template>
