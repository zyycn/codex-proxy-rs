<script setup lang="ts">
import type { Account } from '@/api'

import { ZIconButton, ZTooltip } from '@codex-proxy/ui'
import { Moon, Sun } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import DaybreakFlags from '@/components/daybreak-flags/index.vue'
import DisabledProxyPopover from '@/components/DisabledProxyPopover.vue'
import { accountIdentityLabel } from '@/utils/accountIdentity'
import { stablePresetVisualToneClass } from '@/utils/color'
import AccountSecondaryText from './AccountSecondaryText.vue'

type AccountIdentity = Pick<Account, 'id' | 'email' | 'planType' | 'planTypeDisplay'>
  & Partial<Pick<Account, 'accountId' | 'notes' | 'name' | 'authenticationKind' | 'upstream'>>

const props = withDefaults(
  defineProps<{
    account: AccountIdentity
    size?: 'md' | 'lg'
    scheduleDuty?: Account['scheduleDuty']
    proxy?: Account['outboundProxySummary']
    daybreak?: Account['daybreak']
    showAvatar?: boolean
    showPlan?: boolean
    showNotes?: boolean
  }>(),
  {
    size: 'md',
    showAvatar: true,
    showPlan: false,
    showNotes: false,
  },
)

const { t } = useI18n({ useScope: 'global' })
const disabledProxy = computed(() => props.proxy?.enabled === false
  ? props.proxy
  : null)
const dutyLabel = computed(() => {
  switch (props.scheduleDuty) {
    case 'onDuty': return t('accounts.schedule.duty.onDuty')
    case 'offDuty': return t('accounts.schedule.duty.offDuty')
    case 'quotaReached': return t('accounts.schedule.duty.quotaReached')
    default: return ''
  }
})
const emailText = computed(() => props.account.email?.trim())
const displayTitle = computed(() => {
  const label = accountIdentityLabel(props.account)
  return props.account.authenticationKind !== 'api_key' && label === emailText.value
    ? label.split('@')[0]
    : label
})

const visibleNotes = computed(() => props.showNotes && props.account.notes?.trim()
  ? props.account.notes
  : undefined)

const secondaryText = computed(() => {
  if (visibleNotes.value)
    return visibleNotes.value
  if (props.account.authenticationKind !== 'api_key' && emailText.value !== displayTitle.value)
    return emailText.value
  return undefined
})

const secondaryClass = computed(() => props.size === 'lg' && !visibleNotes.value
  ? 'mt-1 text-z-sm text-z-text-secondary'
  : 'mt-0.5 font-mono text-z-xs leading-4 text-z-text-quaternary')

const initial = computed(() => displayTitle.value.slice(0, 1).toUpperCase())

const avatarSizeClass = computed(() =>
  props.size === 'lg'
    ? 'size-10 text-z-xl'
    : 'size-9 text-z',
)

const avatarToneClass = computed(() => {
  const identity = props.account.id || props.account.email || displayTitle.value
  return stablePresetVisualToneClass(identity)
})
</script>

<template>
  <div class="flex min-w-0 items-center gap-3 @max-md/table:gap-1.5">
    <div
      v-if="showAvatar"
      class="relative inline-flex shrink-0 items-center justify-center rounded-lg font-extrabold"
      :class="[avatarSizeClass, avatarToneClass]"
    >
      {{ initial }}
      <ZTooltip
        v-if="scheduleDuty" class="absolute! -bottom-0.5 rounded-full bg-z-bg-container"
        :class="disabledProxy ? '-left-0.5' : '-right-0.5'"
        :trigger="['hover', 'click']" placement="top" effect="light" :offset="6" :show-after="180" :content="dutyLabel" popper-class="px-3! py-2!"
      >
        <ZIconButton link size="small" class="size-4! rounded-full!" :aria-label="dutyLabel">
          <component :is="scheduleDuty === 'onDuty' ? Sun : Moon" class="size-3" :class="scheduleDuty === 'onDuty' ? 'text-z-orange-text' : 'text-z-purple-text'" aria-hidden="true" />
        </ZIconButton>
      </ZTooltip>
      <DisabledProxyPopover
        v-if="disabledProxy" variant="badge" class="absolute! -right-0.5 -bottom-0.5 rounded-full bg-z-bg-container"
        :name="disabledProxy.name" :requests-blocked="disabledProxy.requestsBlocked"
      />
    </div>
    <div class="min-w-0 flex-1">
      <div class="flex min-w-0 items-center gap-x-2 gap-y-1" :class="{ 'max-sm:flex-wrap': showPlan }">
        <span class="min-w-0 truncate text-z font-heavy text-z-text">
          {{ displayTitle }}
        </span>
        <ZTooltip
          v-if="daybreak?.length"
          class="-mx-1 -my-1 shrink-0"
          :trigger="['hover', 'click']"
          placement="top" effect="light" :offset="6"
          :show-after="240"
          popper-class="px-3! py-2!"
        >
          <ZIconButton size="small" link class="h-6! w-auto! min-w-6 px-1!">
            <DaybreakFlags :tiers="daybreak" />
          </ZIconButton>
          <template #content>
            <DaybreakFlags :tiers="daybreak" explain />
          </template>
        </ZTooltip>
        <AccountPlanBadge v-if="showPlan" class="shrink-0" :upstream="account.upstream" :authentication-kind="account.authenticationKind" :plan-type="account.planType" :plan-type-display="account.planTypeDisplay" size="sm" />
      </div>
      <AccountSecondaryText
        v-if="secondaryText"
        :text="secondaryText"
        :label="visibleNotes ? t('accounts.identity.notes') : t('accounts.identity.email')"
        :class="secondaryClass"
      />
    </div>
  </div>
</template>
