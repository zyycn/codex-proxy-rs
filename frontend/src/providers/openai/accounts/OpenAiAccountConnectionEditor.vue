<script setup lang="ts">
import type { Account } from '@/api'
import { ZFormItem, ZSegmented } from '@codex-proxy/ui'
import { useI18n } from 'vue-i18n'
import ApiKeyFields from './ApiKeyFields.vue'
import { useConnectionEditor } from './useConnectionEditor'

const props = defineProps<{ account: Account, open: boolean, disabled: boolean }>()
const { apiKey, selectedTransport, kind, configurationReady, canSave, change } = useConnectionEditor(() => props.account, () => props.open)
defineExpose({ formModel: apiKey, canSave, change })
const { t } = useI18n({ useScope: 'global' })
const transportOptions = [
  { label: 'WS', value: 'prefer_websocket' },
  { label: 'SSE', value: 'http' },
]
</script>

<template>
  <ApiKeyFields v-if="kind === 'api_key'" v-model="apiKey" editing :disabled="disabled || !configurationReady" />
  <ZFormItem v-else-if="kind === 'transport'" class="col-span-full md:col-span-1" :label="t('accounts.editor.transportLabel')">
    <ZSegmented v-model="selectedTransport" class="w-40" :aria-label="t('accounts.editor.transportLabel')" :options="transportOptions" :disabled="disabled || !configurationReady" />
  </ZFormItem>
</template>
