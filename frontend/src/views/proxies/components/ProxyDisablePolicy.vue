<script setup lang="ts">
import type { ProxyDisabledPolicy } from '@/api'
import { useI18n } from 'vue-i18n'

defineProps<{ policy: ProxyDisabledPolicy }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <template v-if="policy === 'pause_requests'">
    <span class="block font-emphasis">{{ t('proxies.page.pauseRequests') }}</span>
    <span class="mt-0.5 block text-z-sm font-normal text-z-text-secondary">
      {{ t('proxies.page.blockDescription') }}
      <span class="block">{{ t('proxies.page.sessionMigration') }}</span>
    </span>
  </template>
  <template v-else>
    <span class="block font-emphasis">{{ t('proxies.page.useDefault') }}</span>
    <span class="mt-0.5 block text-z-sm font-normal text-z-text-secondary">{{ t('proxies.page.disableDescription') }}</span>
  </template>
</template>
