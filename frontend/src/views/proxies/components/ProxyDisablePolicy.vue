<script setup lang="ts">
import { useI18n } from 'vue-i18n'

defineProps<{ blocked: boolean }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <span class="block font-emphasis">{{ blocked ? t('proxies.page.pauseRequests') : t('proxies.page.useDefault') }}</span>
  <span class="mt-0.5 block text-z-sm font-normal text-z-text-secondary">
    {{ blocked ? t('proxies.page.blockDescription') : t('proxies.page.disableDescription') }}
    <span v-if="blocked" class="block">{{ t('proxies.page.sessionMigration') }}</span>
  </span>
</template>
