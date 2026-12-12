<script setup lang="ts">
import type { Account } from '@/api'
import { ZPopover } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountUsageWindow from '@/components/account-usage-window/index.vue'
import { quotaWindowLabel, quotaWindowPresentation, quotaWindowTokens } from '@/components/account-usage-window/presenter'
import { groupedAccountQuotaWindows, usageWindowLabels, visibleSummaryQuotaWindows } from '../../constants'
import AccountQuotaWindowDetails from '../AccountQuotaWindowDetails.vue'
import AccountCapacityIndicator from './AccountCapacityIndicator.vue'
import { recentlyUsedQuotaEntry, representativeQuotaWindow } from './presenter'

const props = defineProps<{
  account: Account
}>()

const emit = defineEmits<{ showConcurrency: [] }>()

const { t } = useI18n({ useScope: 'global' })

const localUsageOnly = computed(() => props.account.authenticationKind === 'api_key' && !props.account.upstream?.discovered)

// 互联列表只展示此 Key 的消费限额，池内各账号的百分比不能代表整个上游
const quotaWindows = computed(() => props.account.upstream?.discovered
  ? props.account.quota.windows.filter(window => window.amount)
  : props.account.quota.windows)
const visibleQuotaWindows = computed(() => visibleSummaryQuotaWindows(quotaWindows.value))
const summaryEntries = computed(() => props.account.upstream?.discovered && visibleQuotaWindows.value.length
  ? [
      {
        key: 'upstream-key',
        label: t('accounts.quota.general'),
        windows: visibleQuotaWindows.value,
      },
    ]
  : groupedAccountQuotaWindows(visibleQuotaWindows.value))
const recentUsageEntry = computed(() => recentlyUsedQuotaEntry(
  summaryEntries.value,
  props.account.usage.models,
))
const windows = computed(() => recentUsageEntry.value?.windows ?? [])
const detailHeading = computed(() => recentUsageEntry.value
  ? recentUsageEntry.value.label
  : t('accounts.upstream.quota'))
const detailTitle = computed(() => detailHeading.value ?? (windows.value[0]
  ? quotaWindowLabel(windows.value[0])
  : t('accounts.quota.quotaDetails')))
const currentUsageWindow = computed(() => representativeQuotaWindow(recentUsageEntry.value))
const hasQuotaWindow = computed(() => !!currentUsageWindow.value || windows.value.some(window => window.amount))
const windowItems = computed(() => windows.value.map(window => ({
  window,
  label: quotaWindowLabel(window),
  presentation: quotaWindowPresentation(window, '2px'),
})))
const tokenDisplay = computed(() => {
  const window = currentUsageWindow.value ?? windows.value[0]
  if (window && !localUsageOnly.value) {
    const tokens = quotaWindowTokens(window)
    return tokens?.total === 0
      ? null
      : tokens?.display ?? '—'
  }

  const usage = props.account.usage
  if (usage.totalTokens === 0)
    return null

  return localUsageOnly.value || (usage.totalTokens ?? 0) > 0
    ? usage.totalTokensDisplay
    : null
})
const currentUsageDisplay = computed(() => currentUsageWindow.value?.usedPercentDisplay ?? '—')
const currentUsageTextClass = computed(() => currentUsageWindow.value
  ? quotaWindowPresentation(currentUsageWindow.value, '2px').percentTextClass
  : 'text-z-text-quaternary')
const additionalEntryCount = computed(() => Math.max(summaryEntries.value.length - 1, 0))
</script>

<template>
  <div class="box-border grid min-h-16.5 w-full min-w-0 content-center gap-1.5 py-1.5">
    <div
      v-if="tokenDisplay || currentUsageWindow"
      class="flex min-w-0 items-baseline justify-between gap-2 leading-none"
    >
      <span
        v-if="tokenDisplay"
        class="flex min-w-0 items-baseline gap-1 font-mono tabular-nums"
      >
        <strong class="truncate text-z-xs font-heavy text-z-text">
          {{ tokenDisplay }}
        </strong>
        <span class="shrink-0 text-[9px] font-emphasis tracking-[0.02em] text-z-text-quaternary">
          {{ t('common.units.tokens') }}
        </span>
      </span>
      <span
        v-if="currentUsageWindow"
        class="ml-auto flex shrink-0 items-baseline gap-1 text-[9px] font-emphasis text-z-text-quaternary"
      >
        <span>{{ t('accounts.quota.usageRate') }}</span>
        <strong class="font-mono font-heavy tabular-nums" :class="currentUsageTextClass">
          {{ currentUsageDisplay }}
        </strong>
      </span>
    </div>

    <div v-if="localUsageOnly" class="grid min-w-0 gap-1.5">
      <div class="flex min-w-0 items-start justify-between gap-2 leading-3">
        <span class="truncate text-[10px] font-bold text-z-text-quaternary">{{ usageWindowLabels[account.usage.windowKind] }}</span>
        <AccountCapacityIndicator :capacity="account.capacity" @show-details="emit('showConcurrency')" />
      </div>
      <div class="h-1 w-full rounded-full bg-z-success" aria-hidden="true" />
    </div>
    <div v-else class="flex min-w-0 items-end gap-2">
      <!-- 共用列轨道为容量留位，进度条仍铺满整行，容量标记独立于额度弹层 -->
      <div class="grid min-w-0 flex-1 grid-cols-[minmax(0,1fr)_auto] gap-x-2">
        <ZPopover class="col-span-full col-start-1 row-start-1 grid! w-full grid-cols-subgrid" trigger="hover-click" placement="right" :offset="12" :hover-delay="240">
          <template #reference="{ open }">
            <button
              type="button"
              class="col-span-full grid w-full min-w-0 grid-cols-subgrid cursor-pointer rounded-sm border-0 bg-transparent p-0 text-left outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
              :aria-label="t('accounts.quota.viewDetails', { detailTitle })"
              :aria-expanded="open"
              aria-haspopup="dialog"
            >
              <div v-if="hasQuotaWindow" class="col-span-full grid min-w-0 grid-cols-subgrid gap-y-1.5">
                <span class="min-w-0 truncate text-[10px] leading-3 font-bold text-z-text-quaternary">
                  {{ detailTitle }}
                </span>
                <div class="col-span-full grid min-w-0 auto-cols-fr grid-flow-col gap-1">
                  <div
                    v-for="{ window, label, presentation } in windowItems"
                    :key="window.key"
                    class="h-1 w-full overflow-hidden rounded-full bg-z-border-secondary"
                    role="progressbar"
                    :aria-label="label"
                    aria-valuemin="0"
                    aria-valuemax="100"
                    :aria-valuenow="window.stale ? undefined : window.usedPercent ?? undefined"
                    :aria-valuetext="window.usedPercentDisplay"
                  >
                    <div
                      class="h-full rounded-full transition-[width,background-color] duration-200 motion-reduce:transition-none"
                      :class="presentation.barClass"
                      :style="presentation.barStyle"
                    />
                  </div>
                </div>
              </div>
              <AccountUsageWindow
                v-else
                class="col-span-full grid! grid-cols-subgrid"
                :window="windows[0]"
                variant="compact"
                :show-local-value="false"
                :show-percentage="false"
              />
            </button>
          </template>

          <AccountQuotaWindowDetails :label="detailHeading" :windows="windows" />
        </ZPopover>
        <AccountCapacityIndicator
          :capacity="account.capacity" class="z-1 col-start-2 row-start-1 self-start"
          @show-details="emit('showConcurrency')"
        />
      </div>
      <span
        v-if="additionalEntryCount > 0"
        class="grid h-5 min-w-5 shrink-0 place-items-center rounded-z bg-current/10 px-1 font-mono text-[9px] font-heavy tabular-nums text-z-text-tertiary"
      >
        +{{ additionalEntryCount }}
      </span>
    </div>
  </div>
</template>
