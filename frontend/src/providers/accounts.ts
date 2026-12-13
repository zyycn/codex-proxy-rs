import type { Component } from 'vue'
import type { BuiltinProvider } from './catalog'
import type { AccountConnectionUpdate } from '@/api'
import ApiKeyConnectionEditor from '@/components/api-key-account/ApiKeyConnectionEditor.vue'
import ApiKeyImportForm from '@/components/api-key-account/ApiKeyImportForm.vue'
import { t } from '@/i18n'
import { formatAuthenticationLabel, isBuiltinProvider } from './catalog'
import { transportOnlyKinds } from './openai/accounts/connection'
import { splitDocument, tokenDocuments } from './openai/accounts/import'
import OpenAiAccountConnectionEditor from './openai/accounts/OpenAiAccountConnectionEditor.vue'
import OpenAiApiKeyImportForm from './openai/accounts/OpenAiApiKeyImportForm.vue'

export type AccountImportMode = 'oauth' | 'siwc' | 'api_key' | 'access_token' | 'refresh_token' | 'json'
type Document = Record<string, unknown>

export function isAuthorizationMode(mode: AccountImportMode) {
  return mode === 'oauth' || mode === 'siwc'
}

export interface AccountConnectionForm {
  readonly formModel: object
  readonly canSave: boolean
  readonly change?: AccountConnectionUpdate
}

interface ProviderAccounts {
  modes: readonly AccountImportMode[]
  imageModelPresets?: readonly string[]
  callback: (mode: AccountImportMode) => { callbackLabel: string, callbackPlaceholder: string, description: string }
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
      'siwc',
      'api_key',
      'access_token',
      'refresh_token',
      'json',
    ],
    callback: mode => mode === 'siwc'
      ? fullCallback()
      : {
          callbackLabel: t('accounts.onboarding.callbackAddress'),
          callbackPlaceholder: 'http://localhost:1455/auth/callback?code=...&state=...',
          description: t('accounts.onboarding.callbackHelp'),
        },
    apiKeyImportForm: OpenAiApiKeyImportForm,
    connectionEditor: {
      authenticationKinds: [...transportOnlyKinds, 'api_key'],
      component: OpenAiAccountConnectionEditor,
      sharesSchedulingRow: true,
    },
    // Codex 原生生图使用 gpt-image-2，另保留 gpt-image-1.5 供客户端显式选择
    imageModelPresets: ['gpt-image-2', 'gpt-image-1.5'],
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
    apiKeyImportForm: ApiKeyImportForm,
    apiKeyFormProps: { baseUrlPlaceholder: 'https://relay.example/antigravity/v1beta' },
    connectionEditor: {
      authenticationKinds: ['api_key'],
      component: ApiKeyConnectionEditor,
    },
    callback: fullCallback,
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

export function oauthCallback(provider: string | undefined, mode: AccountImportMode) {
  return (providerAccounts(provider)?.callback ?? fullCallback)(mode)
}

export function importModeOptions(provider?: string) {
  const labels: Record<AccountImportMode, string> = {
    oauth: formatAuthenticationLabel('oauth'),
    siwc: formatAuthenticationLabel('siwc'),
    api_key: formatAuthenticationLabel('api_key'),
    access_token: 'AT',
    refresh_token: 'RT',
    json: t('accounts.onboarding.accountFile'),
  }
  return (providerAccounts(provider)?.modes ?? []).map(value => ({ value, label: labels[value] }))
}
