import type { Component } from 'vue'
import type { BuiltinProvider } from './catalog'
import type { AccountConnectionUpdate } from '@/api'
import ApiKeyConnectionEditor from '@/components/api-key-account/ApiKeyConnectionEditor.vue'
import ApiKeyImportForm from '@/components/api-key-account/ApiKeyImportForm.vue'
import { t } from '@/i18n'
import { upstreamTestFailure } from './antigravity/accounts'
import { formatAuthenticationLabel, isBuiltinProvider } from './catalog'
import { splitDocument, tokenDocuments } from './openai/accounts/import'
import OpenAiAccountConnectionEditor from './openai/accounts/OpenAiAccountConnectionEditor.vue'
import OpenAiApiKeyImportForm from './openai/accounts/OpenAiApiKeyImportForm.vue'

export type AccountImportMode = 'oauth' | 'api_key' | 'access_token' | 'refresh_token' | 'json'
type Document = Record<string, unknown>

export interface AccountConnectionForm {
  readonly formModel: object
  readonly canSave: boolean
  readonly change?: AccountConnectionUpdate
}

interface ProviderAccounts {
  modes: readonly AccountImportMode[]
  imageModelPresets?: readonly string[]
  upstreamTestFailure?: (status?: number | null, providerErrorCode?: string | null) => string | undefined
  callback: () => { callbackLabel: string, callbackPlaceholder: string, description: string }
  apiKeyImportForm?: Component
  apiKeyFormProps?: { baseUrlPlaceholder: string }
  connectionEditor?: {
    authenticationKinds: readonly string[]
    component: Component & (new () => AccountConnectionForm)
    sharesSchedulingRow?: boolean
  }
  tokenDocuments?: (mode: 'access_token' | 'refresh_token', text: string) => Document[]
  splitDocument?: (document: Document) => Document[]
}

const providers: Record<BuiltinProvider, ProviderAccounts> = {
  openai: {
    modes: [
      'oauth',
      'api_key',
      'access_token',
      'refresh_token',
      'json',
    ],
    callback: () => ({
      callbackLabel: t('accounts.onboarding.callbackAddress'),
      callbackPlaceholder: 'http://localhost:1455/auth/callback?code=...&state=...',
      description: t('accounts.onboarding.callbackHelp'),
    }),
    apiKeyImportForm: OpenAiApiKeyImportForm,
    connectionEditor: {
      authenticationKinds: ['oauth', 'api_key'],
      component: OpenAiAccountConnectionEditor,
      sharesSchedulingRow: true,
    },
    imageModelPresets: [
      'gpt-image-2.6-sunburst',
      'gpt-image-2.6-flare',
      'gpt-image-2.5-sunburst',
      'gpt-image-2.5-flare',
      'gpt-image-2',
    ],
    tokenDocuments,
    splitDocument,
  },
  xai: {
    modes: ['oauth', 'api_key', 'json'],
    apiKeyImportForm: ApiKeyImportForm,
    apiKeyFormProps: { baseUrlPlaceholder: 'https://api.x.ai/v1' },
    connectionEditor: {
      authenticationKinds: ['api_key'],
      component: ApiKeyConnectionEditor,
    },
    callback: () => ({
      callbackLabel: t('accounts.onboarding.callbackLabel'),
      callbackPlaceholder: t('accounts.onboarding.callbackPlaceholder'),
      description: t('accounts.onboarding.callbackHelp'),
    }),
  },
  antigravity: {
    modes: ['oauth', 'api_key', 'json'],
    upstreamTestFailure,
    apiKeyImportForm: ApiKeyImportForm,
    apiKeyFormProps: { baseUrlPlaceholder: 'https://relay.example/antigravity/v1beta' },
    connectionEditor: {
      authenticationKinds: ['api_key'],
      component: ApiKeyConnectionEditor,
    },
    callback: () => ({
      callbackLabel: t('accounts.onboarding.authorizationCode'),
      callbackPlaceholder: t('accounts.onboarding.authorizationCodePlaceholder'),
      description: t('accounts.onboarding.antigravityCallbackHelp'),
    }),
  },
}

export function providerAccounts(provider?: string) {
  return isBuiltinProvider(provider)
    ? providers[provider]
    : undefined
}

function fullCallback() {
  return {
    callbackLabel: t('accounts.onboarding.callbackAddress'),
    callbackPlaceholder: t('accounts.onboarding.fullCallbackPlaceholder'),
    description: t('accounts.onboarding.fullCallbackHelp'),
  }
}

export function oauthCallback(provider?: string) {
  return (providerAccounts(provider)?.callback ?? fullCallback)()
}

export function importModeOptions(provider?: string) {
  const labels: Record<AccountImportMode, string> = {
    oauth: formatAuthenticationLabel('oauth'),
    api_key: formatAuthenticationLabel('api_key'),
    access_token: 'AT',
    refresh_token: 'RT',
    json: t('accounts.onboarding.accountFile'),
  }
  return (providerAccounts(provider)?.modes ?? []).map(value => ({ value, label: labels[value] }))
}
