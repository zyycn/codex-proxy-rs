import { t } from '@/i18n'

export function upstreamTestFailure(status?: number | null, providerErrorCode?: string | null) {
  if (status === 401)
    return t('accounts.connectionTest.errors.googleCredentials')
  if (status === 403) {
    return providerErrorCode === 'VALIDATION_REQUIRED'
      ? t('accounts.connectionTest.errors.googleVerification')
      : t('accounts.connectionTest.errors.googleAccessDenied')
  }
}
