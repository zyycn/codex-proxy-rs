<script setup lang="ts">
import type { AccountResetCreditAutomation } from '@/api'

import { ZButton, ZIconButton, ZPopover, ZSwitch } from '@codex-proxy/ui'
import { CircleHelp, Clock3 } from '@lucide/vue'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRouter } from 'vue-router'
import { getAccountResetCreditAutomation, setAccountResetCreditAutomation } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'

const props = defineProps<{ accountId: string }>()

const { t } = useI18n({ useScope: 'global' })

const router = useRouter()
const status = shallowRef<AccountResetCreditAutomation>()
const switchEnabled = shallowRef(false)
const loadAction = useAsyncAction()
const saveAction = useAsyncAction()
const busy = computed(() => loadAction.loading.value || saveAction.loading.value)
const timingLabel = computed(() => {
  if (!status.value)
    return t('accounts.quotaReset.setTiming')
  const { weeklyTriggerRemainingPercent, leadMinutes } = status.value
  if (status.value.alsoOnExpiry && weeklyTriggerRemainingPercent != null)
    return t('accounts.quotaReset.combinedTiming', { leadMinutes, percent: weeklyTriggerRemainingPercent })
  return weeklyTriggerRemainingPercent == null
    ? t('accounts.quotaReset.minutesInAdvance', { leadMinutes })
    : t('accounts.quotaReset.weeklyThreshold', { percent: weeklyTriggerRemainingPercent })
})
const resultText = computed(() => {
  switch (status.value?.lastResult) {
    case 'pending': return status.value?.enabled
      ? t('accounts.quotaReset.automation.confirming')
      : t('accounts.quotaReset.automation.unconfirmed')
    case 'expired_unknown': return t('accounts.quotaReset.automation.expiredUnconfirmed')
    case 'discovery_failed': return t('accounts.quotaReset.automation.queryFailed')
    case 'weekly_quota_above_threshold': return t('accounts.quotaReset.automation.aboveThreshold')
    case 'awaiting_weekly_recovery': return t('accounts.quotaReset.automation.awaitingWeeklyRecovery')
    case 'weekly_quota_unavailable': return t('accounts.quotaReset.automation.quotaUnavailable')
    case 'nothing_to_reset': return t('accounts.quotaReset.automation.resetNotNeeded')
    case 'not_redeemed': return t('accounts.quotaReset.automation.resetIncomplete')
    default: return ''
  }
})

async function load() {
  const accountId = props.accountId
  await loadAction.run(async () => {
    const result = await getAccountResetCreditAutomation({ accountId })
    if (props.accountId === accountId) {
      status.value = result
      switchEnabled.value = result.enabled
    }
  })
}

async function toggle(enabled: boolean) {
  const accountId = props.accountId
  switchEnabled.value = enabled
  await saveAction.run(async () => {
    const result = await setAccountResetCreditAutomation({ accountId, enabled })
    if (props.accountId === accountId)
      status.value = result
  })
  if (props.accountId === accountId)
    switchEnabled.value = status.value?.enabled ?? false
}

watch(() => props.accountId, () => {
  status.value = undefined
  switchEnabled.value = false
  void load()
}, { immediate: true })
</script>

<template>
  <section class="grid gap-2 rounded-z bg-z-fill-quaternary px-4 py-3" :aria-label="t('accounts.quotaReset.automaticallyUseResetCard')">
    <div class="flex items-center gap-3">
      <div class="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-x-2 gap-y-1">
        <div class="flex items-center gap-1">
          <h3 class="m-0 text-z-sm font-heavy text-z-text">
            {{ t('accounts.quotaReset.automaticallyUseResetCard') }}
          </h3>
          <ZPopover trigger="hover" placement="bottom-start" role="tooltip">
            <template #reference="{ open, id }">
              <ZIconButton link size="small" class="size-6! p-0!" :aria-label="t('accounts.quotaReset.automaticUsageRules')" :aria-describedby="open ? id : undefined">
                <CircleHelp class="size-3.5" />
              </ZIconButton>
            </template>
            <div class="grid max-w-64 gap-2 p-3 text-z-xs leading-relaxed text-z-text-secondary">
              <p>{{ t('accounts.quotaReset.automation.scheduleHelp') }}</p>
              <p>{{ t('accounts.quotaReset.automation.verifyHelp') }}</p>
            </div>
          </ZPopover>
        </div>
        <ZButton size="small" text class="h-auto! min-w-0 shrink! max-sm:px-1!" :aria-label="t('accounts.quotaReset.setTiming')" @click="router.push('/settings#reset-credits')">
          <template #icon>
            <Clock3 class="size-3.5" />
          </template>
          <span class="text-start text-[11px] leading-4 font-medium whitespace-pre-line">{{ timingLabel }}</span>
        </ZButton>
      </div>
      <ZSwitch
        class="reset-credit-switch shrink-0"
        :model-value="switchEnabled"
        :disabled="busy || !status"
        :aria-label="t('accounts.quotaReset.automation.label')"
        @update:model-value="toggle"
      />
    </div>
    <p v-if="status?.enabled && status.nextConsumeAtDisplay" class="text-z-xs text-z-text-secondary">
      {{ t('accounts.quotaReset.nextUse', { nextConsumeAtDisplay: status.nextConsumeAtDisplay }) }}
    </p>
    <p v-if="resultText" class="text-z-xs text-z-warning" role="status">
      {{ resultText }}
    </p>
  </section>
</template>

<style scoped>
.reset-credit-switch :deep(input:not(:checked) + span) {
  background-color: var(--z-switch-unchecked-bg);
}
</style>
