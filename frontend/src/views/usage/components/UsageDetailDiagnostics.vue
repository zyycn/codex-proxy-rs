<script setup lang="ts">
import type { UsageRecordDetail } from '@/api'
import { useI18n } from 'vue-i18n'
import UsageAttemptHistory from './UsageAttemptHistory.vue'
import UsageDetailCodePanel from './UsageDetailCodePanel.vue'
import UsageDetailDisclosure from './UsageDetailDisclosure.vue'
import UsagePluginTrace from './UsagePluginTrace.vue'

defineProps<{ record: UsageRecordDetail }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <UsageAttemptHistory :attempts="record.attempts" :complete="record.attemptsComplete" />
  <UsagePluginTrace v-if="record.pluginTrace" :trace="record.pluginTrace" />

  <UsageDetailDisclosure v-if="Object.keys(record.metadata).length" :title="t('usage.error.diagnosticData')">
    <UsageDetailCodePanel
      :title="t('usage.error.metadata')"
      max-height="min(32dvh, 340px)"
      :content="JSON.stringify(record.metadata, null, 2)"
    />
  </UsageDetailDisclosure>
</template>
