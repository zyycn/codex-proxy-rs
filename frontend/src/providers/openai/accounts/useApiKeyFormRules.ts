import type { FormRules } from '@codex-proxy/ui'
import type { ApiKeyAccountForm } from './connection'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

export function useApiKeyFormRules() {
  const { t } = useI18n({ useScope: 'global' })
  return computed<FormRules<ApiKeyAccountForm>>(() => ({
    protocol: {
      required: true,
      trigger: 'change',
      message: t('accounts.credentials.validation.protocolRequired'),
    },
    transport: {
      required: true,
      trigger: 'change',
      message: t('accounts.credentials.validation.transportRequired'),
    },
  }))
}
