<script setup lang="ts">
import type { PluginInstance } from '@/api'
import { useI18n } from 'vue-i18n'

defineProps<{ instance: PluginInstance }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div v-if="instance.providerImpact" class="grid gap-1 wrap-anywhere text-z-xs text-z-text-secondary">
    <span>
      {{ t('plugins.uninstall.providerImpact', {
        accounts: instance.providerImpact.accountCount,
        memberships: instance.providerImpact.groupMembershipCount,
        active: instance.providerImpact.activeRequestCount,
      }) }}
    </span>
    <span>{{ t('plugins.uninstall.aliases', { aliases: instance.providerImpact.aliases.join(', ') || '—' }) }}</span>
  </div>
</template>
