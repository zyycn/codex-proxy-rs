import type { Account, AccountImportTask } from '@/api'
import { computed, ref, shallowRef, watch } from 'vue'
import { createAccountImportTask, importAccounts, replaceAccountCredential } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { providerAccounts } from '@/providers/accounts'
import { isBuiltinProvider } from '@/providers/catalog'
import { errorMessage, generateRequestId } from '@/utils/operation'
import { accountCreateProvider, accountCreateSourceKey, accountImportSettings, emptyAccountCreateForm } from '../utils/accountCreate'
import { accountImportBatches, accountImportDocuments, mixedImportDocuments } from '../utils/accountImport'
import { useAccountAuthorization } from './useAccountAuthorization'

export function useAccountOnboarding(options: {
  reload: () => Promise<unknown>
  onImportTaskCreated: (task: AccountImportTask, reveal?: boolean) => void
}) {
  const createModalOpen = shallowRef(false)
  const reauthorizingAccount = shallowRef<Account | null>(null)
  const creatingAccountAction = useAsyncAction()
  const createForm = ref(emptyAccountCreateForm())
  const authorization = useAccountAuthorization(() => finishCreate(reauthorizingAccount.value
    ? t('accounts.onboarding.reauthorized')
    : t('accounts.onboarding.accountAdded')))
  let submissionIds: string[] = []
  watch(createForm, () => {
    submissionIds = []
  }, { deep: true, flush: 'sync' })

  const showCreateModal = computed({
    get: () => createModalOpen.value,
    set: (value: boolean) => {
      createModalOpen.value = value
      if (!value)
        authorization.cancel()
    },
  })

  function clearCreate() {
    authorization.reset()
    reauthorizingAccount.value = null
    createForm.value = emptyAccountCreateForm()
  }

  function requireImportProvider(provider: string | undefined) {
    if (!provider)
      throw new Error(t('accounts.onboarding.providerRequired'))
    if (!isBuiltinProvider(provider))
      throw new Error(t('accounts.onboarding.accountPlatformIsNotSupported'))
    return provider
  }

  async function handleCreate(document?: Record<string, unknown>) {
    if (createForm.value.mode === 'oauth') {
      await authorization.complete()
      return
    }
    let submitted = 0
    await creatingAccountAction.run(async () => {
      const form = createForm.value
      const settings = accountImportSettings(form)
      const outboundProxyId = form.proxyMode === 'proxy'
        ? form.proxyId.trim()
        : undefined
      const mode = form.mode
      if (mode === 'oauth')
        return
      const provider = accountCreateProvider(form)
      const target = reauthorizingAccount.value
      if (mode === 'api_key') {
        const id = requireImportProvider(provider)
        if (!document || !providerAccounts(id)?.modes.includes(mode))
          throw new Error(t('accounts.onboarding.apiKeyUnsupported'))
        if (target) {
          await replaceAccountCredential({ accountId: target.id, data: document })
          await finishCreate(t('accounts.onboarding.reauthorized'))
        }
        else {
          await importAccounts({
            provider: id,
            settings,
            outboundProxyId,
            data: document,
          })
          await finishCreate(t('accounts.onboarding.apiKeyAccountAdded'))
        }
        return
      }
      const documents = form.source?.kind === 'bundle'
        ? mixedImportDocuments(form.importTexts.json)
        : accountImportDocuments(requireImportProvider(provider), mode, form.importTexts[mode])
      if (target) {
        const [entry] = documents
        if (documents.length !== 1 || !entry || entry.provider !== target.provider)
          throw new Error(t('accounts.onboarding.singleReplacementRequired'))
        await replaceAccountCredential({ accountId: target.id, data: entry.document })
        await finishCreate(t('accounts.onboarding.reauthorized'))
        return
      }
      for (const document of documents)
        requireImportProvider(document.provider)
      const batches = accountImportBatches(documents.map(entry => ({
        provider: entry.provider,
        data: entry.document,
        settings: documents.length === 1
          ? settings
          : { ...settings, name: undefined },
        outboundProxyId,
      })))
      // 同一输入重试时复用每批标识，恢复丢失响应或部分提交，不重复执行 RT 交换
      const ids = submissionIds
      for (const [index, items] of batches.entries()) {
        const task = await createAccountImportTask({ submissionId: ids[index] ??= generateRequestId(), items })
        submitted += 1
        const finished = index === batches.length - 1
        if (finished)
          showCreateModal.value = false
        options.onImportTaskCreated(task, finished)
      }
      ZNotification.success({
        message: submitted > 1
          ? t('accounts.onboarding.importTasksCreated', { submitted })
          : t('accounts.onboarding.importTaskCreated'),
      })
    }, {
      onError: () => {
        if (submitted) {
          ZNotification.warning({
            message: t('accounts.onboarding.partialSubmission'),
          })
        }
      },
    })
  }

  async function handleAuthorizeOAuth() {
    if (authorization.busy.value)
      return
    try {
      const form = createForm.value
      const provider = accountCreateProvider(form)
      const account = reauthorizingAccount.value
      const canAuthorize = account
        ? account.capabilities.reauthorize
        : providerAccounts(provider)?.modes.includes('oauth')
      if (!provider || !canAuthorize)
        throw new Error(t('accounts.onboarding.accountPlatformIsNotSupported'))
      await authorization.start({
        start: {
          provider,
          name: account?.name ?? form.name.trim(),
          accountId: account?.id,
          outboundProxyId: account
            ? undefined
            : form.proxyMode === 'proxy'
              ? form.proxyId.trim()
              : undefined,
        },
        settings: account
          ? undefined
          : accountImportSettings(form),
      })
    }
    catch (cause) {
      ZNotification.error({
        message: errorMessage(cause, t('accounts.onboarding.failedToStartAuthorization')),
      })
    }
  }

  function openCreateAccount() {
    authorization.reset()
    reauthorizingAccount.value = null
    createForm.value = emptyAccountCreateForm()
    showCreateModal.value = true
  }

  function openReauthorizeAccount(account: Account) {
    if (account.provider !== 'openai' && !account.capabilities.reauthorize)
      return
    authorization.reset()
    reauthorizingAccount.value = account
    createForm.value = {
      ...emptyAccountCreateForm(),
      source: { kind: 'provider', id: account.provider },
      name: account.name,
      step: 'import',
    }
    createForm.value.mode = account.authenticationKind === 'api_key'
      ? 'api_key'
      : 'oauth'
    showCreateModal.value = true
  }

  async function finishCreate(message: string) {
    showCreateModal.value = false
    ZNotification.success({ message })
    await options.reload()
  }

  watch(() => accountCreateSourceKey(createForm.value), () => {
    createForm.value = {
      ...createForm.value,
      mode: reauthorizingAccount.value
        ? 'oauth'
        : createForm.value.source?.kind === 'bundle'
          ? 'json'
          : providerAccounts(accountCreateProvider(createForm.value))?.modes[0] ?? 'json',
      importTexts: { access_token: '', refresh_token: '', json: '' },
    }
  }, { flush: 'sync' })

  watch([
    () => accountCreateSourceKey(createForm.value),
    () => createForm.value.mode,
    () => createForm.value.step,
    () => createForm.value.proxyMode,
    () => createForm.value.proxyMode === 'proxy'
      ? createForm.value.proxyId.trim()
      : '',
  ], () => {
    authorization.reset()
  }, { flush: 'sync' })

  return {
    showCreateModal,
    reauthorizingAccount,
    creatingAccount: creatingAccountAction.loading,
    authorization: authorization.view,
    authorizationCallback: authorization.callback,
    createForm,
    handleCreate,
    handleAuthorizeOAuth,
    openCreateAccount,
    openReauthorizeAccount,
    clearCreate,
  }
}
