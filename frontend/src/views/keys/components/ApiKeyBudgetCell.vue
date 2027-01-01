<script setup lang="ts">
import type { ApiKey } from '@/api'
import { useI18n } from 'vue-i18n'

defineProps<{ apiKey: ApiKey }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <dl class="m-0 grid grid-cols-[max-content_minmax(0,1fr)] gap-x-2 gap-y-1 text-xs tabular-nums">
    <dt class="text-right text-z-text-tertiary">
      {{ t('keys.day') }}
    </dt>
    <dd class="m-0 break-all whitespace-normal text-z-text">
      {{ Number(apiKey.dailyLimitUsd) ? `$${apiKey.dailyLimitUsd}` : '∞' }}
    </dd>
    <dt class="text-right text-z-text-tertiary">
      {{ t('keys.week') }}
    </dt>
    <dd class="m-0 break-all whitespace-normal text-z-text">
      {{ Number(apiKey.weeklyLimitUsd) ? `$${apiKey.weeklyLimitUsd}` : '∞' }}
    </dd>
  </dl>
</template>
