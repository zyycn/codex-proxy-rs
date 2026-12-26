<script setup lang="ts">
import type { TableColumn } from '@codex-proxy/ui'

import type { UsageListRecord } from '@/api'
import { ZTable } from '@codex-proxy/ui'

import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { formatRequestBodySize, requestBodySizeClass, usageUserAgent } from './presenter'
import UsageBillingCell from './UsageBillingCell.vue'
import UsageClientIpCell from './UsageClientIpCell.vue'
import UsageErrorCell from './UsageErrorCell.vue'
import UsageLatencyCell from './UsageLatencyCell.vue'
import UsageModelCell from './UsageModelCell.vue'
import UsagePerformanceCell from './UsagePerformanceCell.vue'
import UsagePerformanceHeader from './UsagePerformanceHeader.vue'
import UsageReasoningEffortCell from './UsageReasoningEffortCell.vue'
import UsageRouteCell from './UsageRouteCell.vue'
import UsageTimeCell from './UsageTimeCell.vue'
import UsageTokenCell from './UsageTokenCell.vue'
import UsageTransportCell from './UsageTransportCell.vue'

// 使用记录表只负责该领域的单元格呈现；筛选与分页由页面组合。
withDefaults(
  defineProps<{
    columns: TableColumn<UsageListRecord>[]
    rows: UsageListRecord[]
    loading?: boolean
    emptyText?: string
    showAccountAvatar?: boolean
  }>(),
  {
    loading: false,
    showAccountAvatar: true,
  },
)

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <ZTable
    :columns="columns"
    :data="rows"
    :loading="loading"
    :empty-text="emptyText ?? t('usage.noUsageRecords')"
  >
    <template #clientApiKeyName="{ displayValue }">
      <span
        class="block max-w-full truncate font-mono text-z-sm leading-none font-bold text-z-text"
      >
        {{ displayValue }}
      </span>
    </template>

    <template #provider="{ row }">
      <ProviderIconGroup
        icon-hints
        :platform-icon="row.platformIcon" :provider="String(row.provider || '')"
        :authentication-kind="row.authenticationKind"
      />
    </template>

    <template #accountEmail="{ row }">
      <AccountIdentityCell
        v-if="row.accountId || row.accountName?.trim() || row.accountEmail?.trim()"
        :account="{
          id: row.accountId ?? '',
          name: row.accountName ?? undefined,
          email: row.accountEmail,
          notes: row.accountNotes,
          authenticationKind: row.authenticationKind ?? undefined,
          planType: row.accountPlanType,
          planTypeDisplay: row.accountPlanTypeDisplay ?? '',
        }"
        :show-avatar="showAccountAvatar"
        show-notes
      />
      <span v-else>—</span>
    </template>

    <template #accountPlanType="{ row }">
      <div class="-mx-3 flex min-w-0 justify-center">
        <AccountPlanBadge
          upstream-hint
          wrap
          :authentication-kind="row.authenticationKind ?? undefined"
          :upstream-peer="row.accountUpstreamPeer"
          :plan-type="row.accountPlanType"
          :plan-type-display="row.accountPlanTypeDisplay || ''"
          size="sm"
        />
      </div>
    </template>

    <template #createdAtDisplay="{ row }">
      <UsageTimeCell :value="row.createdAtDisplay" :datetime="row.createdAt" />
    </template>

    <template #clientIp="{ row }">
      <UsageClientIpCell :record="row" />
    </template>

    <template #userAgent="{ row }">
      <span class="block max-w-full wrap-break-word whitespace-normal font-mono text-z-sm leading-[1.4] font-emphasis text-z-text-secondary">
        {{ usageUserAgent(row) }}
      </span>
    </template>

    <template #requestBodyBytes="{ row }">
      <span class="whitespace-nowrap font-mono text-z-sm font-heavy tabular-nums" :class="requestBodySizeClass(row.requestBodyBytes)">
        {{ formatRequestBodySize(row.requestBodyBytes) }}
      </span>
    </template>

    <template #model="{ row }">
      <UsageModelCell :record="row" />
    </template>

    <template #reasoningEffort="{ row }">
      <UsageReasoningEffortCell :record="row" />
    </template>

    <template #route="{ row }">
      <UsageRouteCell :record="row" />
    </template>

    <template #errorMessage="{ row }">
      <UsageErrorCell :record="row" />
    </template>

    <template #transport="{ row }">
      <UsageTransportCell :upstream="row.upstreamTransport" :client="row.clientTransport" />
    </template>

    <template #tokenDetails="{ row }">
      <UsageTokenCell :record="row" />
    </template>

    <template #billing="{ row }">
      <UsageBillingCell :record="row" />
    </template>

    <template #latency="{ row }">
      <UsageLatencyCell :record="row" />
    </template>

    <template #header-performance>
      <UsagePerformanceHeader />
    </template>

    <template #performance="{ row }">
      <UsagePerformanceCell :record="row" />
    </template>

    <template v-if="$slots.actions" #actions="scope">
      <slot name="actions" v-bind="scope" />
    </template>
  </ZTable>
</template>
