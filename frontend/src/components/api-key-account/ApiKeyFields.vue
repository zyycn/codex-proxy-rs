<script setup lang="ts">
import { ZFormItem, ZInput } from '@codex-proxy/ui'
import { useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { useApiKeyFormRules } from './useApiKeyFormRules'

const props = withDefaults(defineProps<{
  disabled?: boolean
  editing?: boolean
  baseUrlPlaceholder?: string
}>(), { baseUrlPlaceholder: 'https://api.example.com/v1' })
const { t } = useI18n({ useScope: 'global' })
const baseUrl = defineModel<string>('baseUrl', { required: true })
const apiKey = defineModel<string>('apiKey', { required: true })
const rules = useApiKeyFormRules(() => !!props.editing)
const baseUrlField = useTemplateRef<InstanceType<typeof ZFormItem>>('baseUrlField')
const apiKeyField = useTemplateRef<InstanceType<typeof ZFormItem>>('apiKeyField')
</script>

<template>
  <ZFormItem ref="baseUrlField" class="col-span-full" prop="connection.base_url" :rules="rules.base_url" :show-message="false" :label="t('common.fields.baseUrl')" required>
    <template #extra>
      <span class="text-z-xs text-z-text-quaternary">{{ t('accounts.credentials.apiPrefix') }}</span>
    </template>
    <ZInput
      v-model="baseUrl"
      type="url"
      :placeholder="baseUrlPlaceholder"
      :disabled="disabled"
      autocomplete="off"
      autocapitalize="none"
      autocorrect="off"
      :spellcheck="false"
      @input="baseUrlField?.clearValidate()"
    />
  </ZFormItem>
  <ZFormItem ref="apiKeyField" class="col-span-full" prop="connection.apiKey" :rules="rules.apiKey" :show-message="false" :label="t('common.fields.apiKey')" :required="!editing">
    <ZInput
      v-model="apiKey"
      type="password"
      :placeholder="editing ? t('accounts.credentials.apiKeyPlaceholder') : t('accounts.credentials.enterUpstreamKey')"
      :disabled="disabled"
      autocomplete="new-password"
      autocapitalize="none"
      autocorrect="off"
      :spellcheck="false"
      @input="apiKeyField?.clearValidate()"
    />
  </ZFormItem>
</template>
