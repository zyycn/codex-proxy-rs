<script setup lang="ts">
import type { Account } from '@/api'

import { ZButton, ZDialog, ZEmpty, ZIconButton, ZPopover, ZSegmented } from '@codex-proxy/ui'

import { ChartNoAxesCombined, CircleAlert, RefreshCw } from '@lucide/vue'
import { useIntervalFn, useNow } from '@vueuse/core'
import { computed, ref, toRef, useId, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { accountIdentityLabel } from '../../utils/accountIdentity'
import ForecastCapacity from './ForecastCapacity.vue'
import ForecastSkeleton from './Skeleton.vue'
import { useAccountQuotaForecast } from './useAccountQuotaForecast'

const props = defineProps<{ account: Account }>()

const emit = defineEmits<{ accountUpdated: [account: Account] }>()

const { t } = useI18n({ useScope: 'global' })
const accountLabel = computed(() => accountIdentityLabel(props.account))
const accountTitle = computed(() => {
  const email = props.account.email?.trim()
  return email && email !== accountLabel.value
    ? `${accountLabel.value}\n${email}`
    : accountLabel.value
})

const open = defineModel<boolean>({ default: false })
const period = ref('weekly')
const explanationOpen = ref(false)
const explanationId = useId()
const { report, loading, refreshing, refresh } = useAccountQuotaForecast(
  toRef(() => props.account.id),
  open,
  account => emit('accountUpdated', account),
)
const { now, pause, resume } = useNow({
  controls: true,
  scheduler: callback => useIntervalFn(callback, 30_000),
})
const options = computed(() => report.value?.forecasts.map(item => ({
  label: item.period === 'weekly'
    ? t('accounts.quotaForecast.weeklyQuota')
    : t('accounts.quotaForecast.monthlyQuota'),
  value: item.period,
})) ?? [
  {
    label: t('accounts.quotaForecast.weeklyQuota'),
    value: 'weekly',
  },
  {
    label: t('accounts.quotaForecast.monthlyQuota'),
    value: 'monthly',
  },
])
const forecast = computed(() => report.value?.forecasts.find(item => item.period === period.value))
const unavailableReason = computed(() => {
  if (forecast.value?.source && new Date(forecast.value.source.resetAt) <= now.value)
    return t('accounts.quotaForecast.windowExpired')
  return forecast.value?.unavailableReason ?? null
})

watch(open, (value) => {
  explanationOpen.value = false
  if (value) {
    period.value = 'weekly'
    resume()
  }
  else {
    pause()
  }
}, { immediate: true })

function handleExplanationKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape' && explanationOpen.value) {
    // 先关闭说明浮层，避免同一次按键也关闭其所属弹窗。
    event.preventDefault()
    event.stopPropagation()
    explanationOpen.value = false
  }
}
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="t('accounts.quotaForecast.quotaForecast')"
    :description="t('accounts.quotaForecast.periodHelp')"
    width="36rem"
  >
    <div class="grid grid-cols-1 gap-4 rounded-z-card bg-z-fill-tertiary/70 p-4 [html[data-theme=light]_&]:bg-z-fill-quaternary/70">
      <div class="flex flex-wrap items-center gap-x-4 gap-y-2.5">
        <div class="flex min-w-0 flex-[1_1_12rem] items-center gap-2">
          <ProviderIconGroup :platform-icon="account.platformIcon" :provider="account.provider" class="shrink-0" />
          <strong class="min-w-0 truncate text-z font-emphasis text-z-text" :title="accountTitle">{{ accountLabel }}</strong>
          <AccountPlanBadge :upstream="account.upstream" :authentication-kind="account.authenticationKind" :plan-type="account.planType" :plan-type-display="account.planTypeDisplay" size="sm" class="max-w-1/2 shrink-0" />
        </div>
        <ZSegmented v-model="period" :aria-label="t('accounts.quotaForecast.forecastPeriod')" :options="options" size="small" class="basis-36 grow sm:grow-0" />
      </div>

      <div aria-live="polite" :aria-busy="loading || refreshing">
        <ForecastSkeleton v-if="loading || refreshing" />
        <template v-else-if="forecast">
          <ZEmpty v-if="unavailableReason" :title="t('accounts.quotaForecast.unpredictableAtMoment')" :description="unavailableReason" :icon="ChartNoAxesCombined" surface="none" class="min-h-72 content-center" />
          <ForecastCapacity v-else :forecast="forecast" />
        </template>
      </div>
    </div>

    <template #footer>
      <div class="mr-auto flex min-w-0 items-center gap-1">
        <span v-if="forecast?.source?.observedAt" class="hidden text-z-xs text-z-text-tertiary sm:block">
          {{ t('accounts.quotaForecast.updated', { observedAtDisplay: forecast.source.observedAtDisplay }) }}
        </span>
        <ZPopover v-model="explanationOpen" trigger="hover-click" placement="top-start" :hover-delay="240">
          <template #reference>
            <ZIconButton
              variant="link"
              :aria-label="t('accounts.quotaForecast.forecastDescription')"
              size="small"
              :aria-expanded="explanationOpen"
              :aria-describedby="explanationOpen ? explanationId : undefined"
              @keydown="handleExplanationKeydown"
            >
              <CircleAlert class="size-3.5" aria-hidden="true" />
            </ZIconButton>
          </template>
          <section :id="explanationId" role="tooltip" class="grid w-96 max-w-[calc(100vw-2rem)] gap-3 p-4 text-z-xs leading-relaxed text-z-text-secondary">
            <h4 class="m-0 font-heavy text-z-text">
              {{ t('accounts.quotaForecast.forReferenceOnly') }}
            </h4>
            <p class="m-0">
              {{ t('accounts.quotaForecast.methodDescription') }}
            </p>
            <p class="m-0">
              {{ t('accounts.quotaForecast.limitations') }}
            </p>
            <p v-if="forecast?.lowSample" class="m-0">
              {{ t('accounts.quotaForecast.limitedData') }}
            </p>
            <p v-if="forecast?.extrapolated" class="m-0">
              {{ t('accounts.quotaForecast.forecastCalculatedByOverDays', { value: forecast.source?.label ?? t('accounts.quotaForecast.currentPeriod'), targetDays: forecast.targetDays }) }}
            </p>
            <p class="m-0">
              {{ t('accounts.quotaForecast.equivalentCostHelp') }}
            </p>
          </section>
        </ZPopover>
      </div>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
      <ZButton type="primary" :loading="refreshing" :disabled="loading" @click="refresh">
        <template #loading>
          <RefreshCw class="size-3.5 motion-safe:animate-spin" />
        </template>
        <template #icon>
          <RefreshCw class="size-3.5" />
        </template>
        {{ t('accounts.quotaForecast.refreshQuota') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
