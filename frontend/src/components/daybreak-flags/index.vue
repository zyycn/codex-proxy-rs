<script setup lang="ts">
import type { DaybreakTier } from '@/api'
import { Flag } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  tiers: DaybreakTier[]
  explain?: boolean
}>()

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <span :class="explain ? 'grid gap-1 text-z-sm leading-5 text-z-text' : 'inline-flex shrink-0 items-center gap-0.5'">
    <span v-for="tier in tiers" :key="tier" class="inline-flex items-center gap-1.5">
      <Flag class="size-3 shrink-0 fill-current" :class="tier === 'blue' ? 'text-z-blue-text' : 'text-z-red-text'" aria-hidden="true" />
      <span :class="{ 'sr-only': !explain }">{{ tier === 'blue' ? t('accounts.daybreak.blue') : t('accounts.daybreak.red') }}</span>
    </span>
  </span>
</template>
