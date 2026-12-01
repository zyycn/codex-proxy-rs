<script setup lang="ts">
import type { Account, AccountConnectionUpdate } from '@/api'
import { computed, ref, shallowRef, watch } from 'vue'
import { getAccountDetail } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'
import ApiKeyFields from './ApiKeyFields.vue'

const props = defineProps<{
  account: Account
  open: boolean
  disabled: boolean
  baseUrlPlaceholder: string
}>()
const connection = ref({ base_url: '', apiKey: '' })
const savedBaseUrl = shallowRef<string>()
const isApiKey = computed(() => props.account.authenticationKind === 'api_key')
const ready = computed(() => savedBaseUrl.value !== undefined)
const request = useRequestState(cause => ZNotification.error({
  message: errorMessage(cause, t('accounts.editor.loadError')),
}))
const canSave = computed(() => !isApiKey.value || ready.value)
const change = computed<AccountConnectionUpdate | undefined>(() => {
  if (!isApiKey.value || !ready.value)
    return undefined
  const { base_url, apiKey } = connection.value
  if (base_url.trim() === savedBaseUrl.value && !apiKey)
    return undefined
  return {
    baseUrl: base_url.trim(),
    apiKey: apiKey || undefined,
  }
})

async function loadConfiguration(accountId: string) {
  const requestId = request.start()
  try {
    const detail = await getAccountDetail({ accountId }, { signal: request.signal, silent: true })
    if (!request.isCurrent(requestId))
      return
    const baseUrl = detail.credentialConfiguration?.base_url
    if (detail.account.authenticationKind !== 'api_key' || typeof baseUrl !== 'string' || !baseUrl.trim())
      throw new Error(t('accounts.editor.apiKeyUnavailable'))
    connection.value = { base_url: baseUrl, apiKey: '' }
    savedBaseUrl.value = baseUrl
  }
  catch (cause) {
    request.fail(requestId, cause)
  }
  finally {
    request.finish(requestId)
  }
}

watch([
  () => props.open,
  () => props.account,
], ([visible, account]) => {
  request.invalidate()
  connection.value = { base_url: '', apiKey: '' }
  savedBaseUrl.value = undefined
  if (visible && isApiKey.value)
    void loadConfiguration(account.id)
}, { immediate: true })

defineExpose({ formModel: connection, canSave, change })
</script>

<template>
  <ApiKeyFields
    v-if="isApiKey"
    v-model:base-url="connection.base_url"
    v-model:api-key="connection.apiKey"
    :base-url-placeholder="baseUrlPlaceholder"
    editing
    :disabled="disabled || !ready"
  />
</template>
