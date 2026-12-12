import type { AccountCreateForm } from './accountCreate'
import type { AccountAuthorizationView } from './useAccountAuthorization'
import { t } from '@/i18n'
import { importModeOptions, isAuthorizationMode, oauthCallback } from '@/providers/accounts'
import { formatAuthenticationLabel, formatProviderLabel } from '@/providers/catalog'
import { accountCreateProvider } from './accountCreate'

export function resolveAccountCreatePresentation(input: {
  form: AccountCreateForm
  authorization: AccountAuthorizationView
  callback: string
  busy: boolean
  reauthorizing: boolean
}) {
  const { form, authorization } = input
  const id = accountCreateProvider(form)
  const { mode } = form
  const siwc = mode === 'siwc'
  const label = siwc
    ? formatAuthenticationLabel(mode)
    : formatProviderLabel(id)
  const authorizing = isAuthorizationMode(mode)
  const isBatch = form.source?.kind === 'bundle'
  const configuring = !input.reauthorizing && form.step === 'settings'
  const modes = importModeOptions(id)
  const available = isBatch || (authorizing && Boolean(authorization.flow)) || modes.some(option => option.value === mode)
  let description = t('accounts.onboarding.jsonDescription')
  if (isBatch)
    description = t('accounts.onboarding.packageDescription')
  else if (siwc)
    description = t('accounts.onboarding.siwcDescription')
  else if (input.reauthorizing)
    description = t('accounts.onboarding.reauthorizeDescription')
  else if (mode === 'oauth')
    description = t('accounts.onboarding.oauthDescription', { label })
  else if (mode === 'api_key')
    description = t('accounts.onboarding.apiKeyDescription', { label })
  else if (mode === 'access_token')
    description = t('accounts.onboarding.pasteAccessTokenLineByLineIf')
  else if (mode === 'refresh_token')
    description = t('accounts.onboarding.refreshTokenDescription')

  let canSubmit = available && !input.busy
  if (authorizing)
    canSubmit &&= Boolean(authorization.flow && input.callback.trim())
  else if (mode !== 'api_key')
    canSubmit &&= Boolean(form.importTexts[mode].trim())

  return {
    configuring,
    isBatch,
    authorizing,
    provider: id,
    modeOptions: modes,
    available,
    modal: {
      title: configuring
        ? t('accounts.onboarding.accountSettings')
        : input.reauthorizing
          ? t('accounts.onboarding.reauthorizeAccount')
          : t('accounts.filters.importAccount'),
      description: configuring
        ? t('accounts.onboarding.settingsDescription')
        : description,
      type: configuring ? 'default' as const : 'info' as const,
      width: configuring ? '42rem' : '36rem',
    },
    oauth: {
      ...oauthCallback(id, mode),
      title: input.reauthorizing
        ? t('accounts.onboarding.reauthorize', { label })
        : t('accounts.onboarding.authorize', { label }),
    },
    importInput: mode === 'access_token'
      ? {
          label: 'Access Token',
          placeholder: t('accounts.onboarding.pasteOneAccessTokenPerLine'),
          uploadable: false,
        }
      : mode === 'refresh_token'
        ? {
            label: 'Refresh Token',
            placeholder: t('accounts.onboarding.pasteOneRefreshTokenPerLine'),
            uploadable: false,
          }
        : {
            label: isBatch
              ? t('accounts.onboarding.batchAccountFiles')
              : t('accounts.onboarding.accountFile'),
            placeholder: isBatch
              ? t('accounts.onboarding.packagePlaceholder')
              : t('accounts.onboarding.pasteAccountJsonContent'),
            uploadable: true,
          },
    canSubmit,
    submitLabel: authorizing
      ? input.reauthorizing
        ? t('accounts.onboarding.completeReauthorization')
        : t('accounts.onboarding.completeImport')
      : isBatch
        ? t('accounts.onboarding.batchImport')
        : t('accounts.filters.importAccount'),
  }
}
