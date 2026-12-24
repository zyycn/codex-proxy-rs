<script setup lang="ts">
import type { Account } from '@/api'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'

defineProps<{
  account: Account
  showNotes?: boolean
}>()
</script>

<template>
  <div class="flex min-w-0 flex-wrap items-center gap-x-4 gap-y-3 rounded-z bg-z-fill-quaternary px-4 py-3.5">
    <AccountIdentityCell
      class="flex-[1_1_12rem]"
      :account="account"
      size="lg"
      :show-notes="showNotes"
    />
    <div class="flex max-w-full items-center gap-2 sm:gap-3">
      <AccountPlanBadge
        :upstream="account.upstream"
        :authentication-kind="account.authenticationKind"
        :plan-type="account.planType"
        :plan-type-display="account.planTypeDisplay"
        size="sm"
      />
      <ProviderIconGroup
        class="shrink-0"
        :platform-icon="account.platformIcon"
        :provider="account.provider"
        :authentication-kind="account.authenticationKind"
      />
      <slot />
    </div>
  </div>
</template>
