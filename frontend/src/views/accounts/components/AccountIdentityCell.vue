<script setup lang="ts">
import type { Account } from '@/api'

import { ZIconButton, ZPopover } from '@codex-proxy/ui'
import { Moon, Sun } from '@lucide/vue'
import { useMediaQuery } from '@vueuse/core'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import DaybreakFlags from '@/components/daybreak-flags/index.vue'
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
    daybreak?: Account['daybreak']
    showPlan?: boolean
    showNotes?: boolean
  }>(),
  {
    size: 'md',
    showPlan: false,
    showNotes: false,
  },
)

const { t } = useI18n({ useScope: 'global' })
const canHover = useMediaQuery('(hover: hover)')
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

const visibleNotes = computed(() => props.showNotes ? props.account.notes : undefined)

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
  <div class="relative flex min-w-0 items-center gap-3" :class="{ 'max-sm:pb-6': daybreak?.length }">
    <div
      class="relative inline-flex shrink-0 items-center justify-center rounded-lg font-extrabold"
      :class="[avatarSizeClass, avatarToneClass]"
    >
      {{ initial }}
      <ZPopover v-if="scheduleDuty" class="absolute! -right-0.5 -bottom-0.5 rounded-full bg-z-bg-container" trigger="hover-click" placement="top" role="tooltip" :hover-delay="180">
        <template #reference="{ id, open }">
          <ZIconButton variant="link" size="small" class="size-4! rounded-full!" :aria-label="dutyLabel" :aria-expanded="open" :aria-describedby="open ? id : undefined">
            <component :is="scheduleDuty === 'onDuty' ? Sun : Moon" class="size-3" :class="scheduleDuty === 'onDuty' ? 'text-z-orange-text' : 'text-z-purple-text'" aria-hidden="true" />
          </ZIconButton>
        </template>
        <div class="px-3 py-2 text-z-xs text-z-text">
          {{ dutyLabel }}
        </div>
      </ZPopover>
    </div>
    <div class="min-w-0 flex-1">
      <div class="flex min-w-0 items-center gap-2">
        <span class="min-w-0 truncate text-z font-heavy text-z-text">
          {{ displayTitle }}
        </span>
        <ZPopover
          v-if="daybreak?.length"
          class="-mx-1 -my-1 shrink-0 max-sm:absolute! max-sm:bottom-0 max-sm:left-0 max-sm:mx-0 max-sm:w-9 max-sm:justify-center"
          :trigger="canHover ? 'hover-click' : 'click'"
          role="tooltip"
          placement="top"
          :hover-delay="240"
        >
          <template #reference="{ id, open }">
            <ZIconButton size="small" variant="link" class="h-6! w-auto! min-w-6 px-1!" :aria-expanded="open" :aria-describedby="open ? id : undefined">
              <DaybreakFlags :tiers="daybreak" />
            </ZIconButton>
          </template>
          <DaybreakFlags :tiers="daybreak" explain class="px-3 py-2" />
        </ZPopover>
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
