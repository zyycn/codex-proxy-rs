<script setup lang="ts">
import type { ApiKeyAccountForm } from './connection'

import { ZFormItem, ZSegmented } from '@codex-proxy/ui'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import ApiKeyCredentialFields from '@/components/api-key-account/ApiKeyFields.vue'

import { useApiKeyFormRules } from './useApiKeyFormRules'

defineProps<{ disabled?: boolean, editing?: boolean }>()
const rules = useApiKeyFormRules()

const { t } = useI18n({ useScope: 'global' })

const form = defineModel<ApiKeyAccountForm>({ required: true })
const protocolOptions = [
  { label: 'Responses', value: 'responses' },
  { label: 'Messages', value: 'messages' },
]
const transportOptions = computed(() => [
  { label: 'SSE', value: 'http' },
  { label: 'WS', value: 'prefer_websocket', disabled: form.value.protocol === 'messages' },
])

function updateProtocol(protocol: string) {
  if (protocol !== 'responses' && protocol !== 'messages')
    return
  form.value = {
    ...form.value,
    protocol,
    transport: protocol === 'messages'
      ? 'http'
      : form.value.transport,
  }
}
</script>

<template>
  <ApiKeyCredentialFields v-model:base-url="form.base_url" v-model:api-key="form.apiKey" :editing="editing" :disabled="disabled" />
  <div class="col-span-full grid grid-cols-2 gap-4.5 md:col-span-1">
    <ZFormItem prop="connection.protocol" :rules="rules.protocol" :show-message="false" :label="t('accounts.credentials.protocolLabel')">
      <ZSegmented class="w-full" :model-value="form.protocol" :aria-label="t('accounts.credentials.protocolLabel')" :options="protocolOptions" :disabled="disabled" @update:model-value="updateProtocol" />
    </ZFormItem>
    <ZFormItem prop="connection.transport" :rules="rules.transport" :show-message="false" :label="t('accounts.credentials.transportLabel')">
      <ZSegmented v-model="form.transport" class="w-full" :aria-label="t('accounts.credentials.transportLabel')" :options="transportOptions" :disabled="disabled" />
    </ZFormItem>
  </div>
</template>
