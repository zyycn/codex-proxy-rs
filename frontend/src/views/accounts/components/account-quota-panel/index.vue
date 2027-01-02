<script setup lang="ts">
import type { Account } from '@/api'

import { ZDialog, ZEmpty, ZScrollbar } from '@codex-proxy/ui'

import { ChartNoAxesCombined, Link2, MonitorSmartphone, RefreshCw, TicketCheck, UserRound } from '@lucide/vue'

import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import { useRefreshSpin } from '@/composables/useRefreshSpin'
import { formatRelativeTime } from '@/utils/relative-time'
import { groupedAccountQuotaWindows, orderedPanelQuotaWindows } from '../../constants'
import AccountDevicesModal from '../account-devices-modal/index.vue'
import AccountProfileModal from '../account-profile-modal/index.vue'
import AccountQuotaForecastModal from '../account-quota-forecast-modal/index.vue'
import AccountQuotaCredits from './Credits.vue'
import AccountQuotaPanelEntry from './Entry.vue'
import QuotaActionButton from './QuotaActionButton.vue'
import QuotaSettings from './QuotaSettings.vue'
import AccountResetCredits from './ResetCredits.vue'
import AccountUpstreamPool from './UpstreamPool.vue'
import { usePoolQuotaWindows } from './usePoolQuotaWindows'

const props = defineProps<{
  account: Account
  refreshing: boolean
}>()

const emit = defineEmits<{
  accountUpdated: [account: Account]
  signedOutAll: []
  refreshQuota: [accountId: string]
  quotaReset: [accountId: string]
}>()

const { t } = useI18n({ useScope: 'global' })
const spinning = useRefreshSpin(() => props.refreshing, useTemplateRef('refreshIcon'))
const poolWindows = usePoolQuotaWindows(() => props.account)
const hasUpstreamPool = computed(() => props.account.upstream?.discovered && (
  props.account.upstream.pool || props.account.upstream.maxConcurrency != null || props.account.upstream.requestsPerMinute != null
  || poolWindows.value.some(window => window.sourceAccountId && !window.amount)
))

const quotaEntries = computed(() => {
  const windows = props.account.quota.windows
  const accountWindows = windows.filter(window => window.accountWide)
  const hasAccountLimit = accountWindows.some(window => typeof window.usedPercent === 'number' || window.amount)
  // 本地滚动统计不是通用额度，不能因此隐藏仅按模型分组的上游额度。
  const visibleWindows = hasAccountLimit || props.account.upstream?.discovered
    ? accountWindows
    : windows.filter(window => !window.sourceAccountId)
  return groupedAccountQuotaWindows(orderedPanelQuotaWindows(visibleWindows))
})
const creditsOpen = shallowRef(false)
const profileOpen = shallowRef(false)
const devicesOpen = shallowRef(false)
const forecastOpen = shallowRef(false)
const requestsBlocked = computed(() => props.account.outboundProxySummary?.requestsBlocked)
const hasPlanBadge = computed(() => Boolean(props.account.planType) || props.account.authenticationKind === 'api_key')
const hasPersonalInfo = computed(() => props.account.capabilities.profile || props.account.capabilities.subscription)
const needsPeerDiscovery = computed(() => props.account.upstream?.discovered === false)
const emptyQuotaTitle = computed(() => props.account.capabilities.quota || props.account.upstream?.discovered
  ? t('accounts.quota.unobserved')
  : t('accounts.quota.queryUnsupported'))
const hasActions = computed(() => {
  const { quotaForecast, quotaRefresh, quotaSettingsSupported, resetCredits, quotaCredits } = props.account.capabilities
  return props.account.capabilities.devices || hasPersonalInfo.value || quotaForecast || quotaRefresh || quotaSettingsSupported || resetCredits || quotaCredits
})
const lastRefreshed = computed(() => {
  const { upstream, quota } = props.account
  if (upstream?.discovered && !upstream.observedAt)
    return undefined
  const refreshedAt = upstream?.discovered ? upstream.observedAtRelative : quota.refreshedAtRelative
  return refreshedAt
    ? t('accounts.quota.lastRefreshed', {
        refreshedAtDisplay: formatRelativeTime(refreshedAt),
      })
    : undefined
})
watch(hasPersonalInfo, (available) => {
  if (!available)
    profileOpen.value = false
})
watch(() => props.account.capabilities.quotaForecast, (available) => {
  if (!available)
    forecastOpen.value = false
})
</script>

<template>
  <section class="flex max-h-72 min-h-0 min-w-0 flex-col rounded-lg bg-z-bg-container p-4 shadow-z-tertiary">
    <div class="mb-3 grid shrink-0 grid-cols-[minmax(0,1fr)_auto] items-start gap-x-3 gap-y-1">
      <h3 class="m-0 text-z-lg font-heavy text-z-text" :class="{ 'min-h-z-control-sm': hasActions }">
        {{ account.upstream?.discovered ? t('accounts.upstream.quota') : t('accounts.quota.accountLimit') }}
      </h3>
      <p
        v-if="(account.capabilities.quota || quotaEntries.length > 0 || account.upstream?.discovered) && (hasPlanBadge || lastRefreshed)"
        class="col-span-2 row-start-2 m-0 flex min-w-0 items-center gap-1.5 text-z-xs font-emphasis text-z-text-secondary"
      >
        <AccountPlanBadge v-if="hasPlanBadge" :upstream="account.upstream" :authentication-kind="account.authenticationKind" :plan-type="account.planType" :plan-type-display="account.planTypeDisplay" size="sm" class="shrink-0" />
        <span v-if="lastRefreshed" class="min-w-0 truncate">{{ lastRefreshed }}</span>
      </p>
      <div v-if="hasActions" class="col-start-2 row-start-1 flex h-lh items-center gap-0.5 text-z-lg [&_svg]:size-3.5 [&_svg]:stroke-2">
        <QuotaActionButton
          v-if="hasPersonalInfo"
          :label="t('accounts.quota.viewPersonalInformation')"
          :disabled="requestsBlocked"
          :pressed="profileOpen"
          @click="profileOpen = true"
        >
          <UserRound class="size-3.5" />
        </QuotaActionButton>
        <QuotaActionButton
          v-if="account.capabilities.devices"
          :label="t('accounts.devices.title')"
          :disabled="requestsBlocked"
          :pressed="devicesOpen"
          aria-haspopup="dialog"
          @click="devicesOpen = true"
        >
          <MonitorSmartphone class="size-3.5" />
        </QuotaActionButton>
        <QuotaSettings
          v-if="account.capabilities.quotaSettingsSupported"
          :key="account.id"
          :account="account"
          @account-updated="emit('accountUpdated', $event)"
        />
        <AccountResetCredits
          v-if="account.capabilities.resetCredits"
          :account="account"
          @account-updated="emit('accountUpdated', $event)"
          @consumed="emit('quotaReset', $event)"
        />
        <template v-else-if="account.capabilities.quotaCredits">
          <QuotaActionButton
            :label="t('accounts.quota.quotaPoints')"
            aria-haspopup="dialog"
            :aria-pressed="creditsOpen || undefined"
            @click="creditsOpen = true"
          >
            <TicketCheck class="size-3.5" />
          </QuotaActionButton>
          <ZDialog v-model="creditsOpen" :title="t('accounts.quota.quotaManagement')" width="36rem">
            <AccountQuotaCredits :key="account.id" :account="account" @account-updated="emit('accountUpdated', $event)" />
          </ZDialog>
        </template>
        <QuotaActionButton
          v-if="account.capabilities.quotaForecast"
          :label="t('accounts.quota.forecastWeeklyMonthlyQuota')"
          aria-haspopup="dialog"
          :pressed="forecastOpen"
          @click="forecastOpen = true"
        >
          <ChartNoAxesCombined class="size-3.5" />
        </QuotaActionButton>
        <QuotaActionButton
          v-if="account.capabilities.quotaRefresh"
          :label="needsPeerDiscovery ? t('accounts.actions.discoverPeer') : t('accounts.quotaForecast.refreshQuota')"
          :loading="spinning"
          :disabled="spinning || requestsBlocked"
          @click="emit('refreshQuota', account.id)"
        >
          <template #loading>
            <span ref="refreshIcon" class="inline-flex motion-safe:animate-spin">
              <RefreshCw class="size-3.5" aria-hidden="true" />
            </span>
          </template>
          <Link2 v-if="needsPeerDiscovery" class="size-3.5" />
          <RefreshCw v-else class="size-3.5" />
        </QuotaActionButton>
      </div>
    </div>

    <div v-if="quotaEntries.length === 0 && !hasUpstreamPool" class="grid flex-1 place-items-center">
      <ZEmpty :title="emptyQuotaTitle" surface="none" />
    </div>
    <div v-else class="flex min-h-0 flex-1 flex-col gap-3">
      <ZScrollbar v-if="quotaEntries.length" height="100%" class="-mr-3 [--z-scrollbar-track-inset-block-start:0px]">
        <div class="grid gap-3 pr-3">
          <AccountQuotaPanelEntry
            v-for="entry in quotaEntries"
            :key="entry.key"
            :label="entry.label"
            :windows="entry.windows"
          />
        </div>
      </ZScrollbar>
      <AccountUpstreamPool v-if="hasUpstreamPool" class="mt-auto" :upstream="account.upstream" :windows="poolWindows" />
    </div>
  </section>

  <AccountDevicesModal
    v-if="account.capabilities.devices"
    v-model="devicesOpen"
    :account="account"
    @signed-out-all="emit('signedOutAll')"
  />
  <AccountProfileModal
    v-if="hasPersonalInfo"
    v-model="profileOpen"
    :account="account"
  />
  <AccountQuotaForecastModal
    v-if="account.capabilities.quotaForecast"
    v-model="forecastOpen"
    :account="account"
    @account-updated="emit('accountUpdated', $event)"
  />
</template>
