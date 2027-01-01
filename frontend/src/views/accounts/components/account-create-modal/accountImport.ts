import { t } from '@/i18n'
import { providerAccounts } from '@/providers/accounts'
import { formatProviderLabel, isBuiltinProvider } from '@/providers/catalog'
import { isRecord } from '@/utils/data'

interface AccountImportDocument {
  provider: string
  document: Record<string, unknown>
}

function parseJson(value: string): unknown {
  try {
    return JSON.parse(value)
  }
  catch {
    throw new Error(t('accounts.import.jsonFormatIsIncorrect'))
  }
}

function splitAccountDocuments(entry: AccountImportDocument): AccountImportDocument[] {
  const split = providerAccounts(entry.provider)?.splitDocument
  return split
    ? split(entry.document).map(document => ({ provider: entry.provider, document }))
    : [entry]
}

export function mixedImportDocuments(text: string): AccountImportDocument[] {
  const value = parseJson(text)
  if (!isRecord(value) || !Array.isArray(value.documents))
    throw new Error(t('accounts.import.batchImportFileMustBeCprMulti'))
  if (value.version !== 1)
    throw new Error(t('accounts.import.jsonFormatIsIncorrect'))
  const documents = value.documents.flatMap((entry): AccountImportDocument[] => {
    if (!isRecord(entry) || typeof entry.provider !== 'string' || !entry.provider.trim())
      throw new Error(t('accounts.import.invalidProvider'))
    if (Array.isArray(entry.accounts) && entry.accounts.length && !('document' in entry)) {
      if (isBuiltinProvider(entry.provider) && !entry.accounts.every(item =>
        isRecord(item) && typeof item.authenticationKind === 'string' && isRecord(item.credentials),
      )) {
        throw new Error(t('accounts.import.jsonFormatIsIncorrect'))
      }
      return splitAccountDocuments({
        provider: entry.provider,
        document: { accounts: entry.accounts },
      })
    }
    if (isBuiltinProvider(entry.provider) || !isRecord(entry.document) || 'accounts' in entry)
      throw new Error(t('accounts.import.jsonFormatIsIncorrect'))
    return splitAccountDocuments({ provider: entry.provider, document: entry.document })
  })
  if (!documents.length)
    throw new Error(t('accounts.import.noAccounts'))
  return documents
}

export function accountImportDocuments(provider: string, mode: string, text: string): AccountImportDocument[] {
  if (mode === 'access_token' || mode === 'refresh_token') {
    const convert = providerAccounts(provider)?.tokenDocuments
    if (!convert)
      throw new Error(t('accounts.onboarding.accountPlatformIsNotSupported'))
    return convert(mode, text).map(document => ({ provider, document }))
  }
  const value = parseJson(text)
  // 原生快捷入口保留 CPR 文件展开，插件文档的字段含义由插件自己解释。
  if (isBuiltinProvider(provider) && isRecord(value) && Array.isArray(value.documents)) {
    const documents = mixedImportDocuments(text).filter(entry => entry.provider === provider)
    if (!documents.length) {
      throw new Error(t('accounts.import.missingProvider', {
        provider: formatProviderLabel(provider),
      }))
    }
    return documents
  }
  if (!isRecord(value))
    throw new Error(t('accounts.import.importFilesMustBeJsonObjects'))
  return splitAccountDocuments({ provider, document: value })
}
