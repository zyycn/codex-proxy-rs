import type { Ref } from 'vue'
import type { Account, AccountUpstream } from '@/api'
import type { RequestOptions } from '@/api/request'
import { computed, ref, shallowReactive, watch } from 'vue'
import {
  batchUpdateAccounts,
  deleteAccounts,
  exportAccounts,
  getAccountDetail,
  getAccountModelCatalog,
  MAX_ACCOUNT_BATCH_UPDATE,
  recoverAccount,
  refreshAccount,
  refreshAccountQuota,
} from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useDownload } from '@/composables/useDownload'
import { useIdSet } from '@/composables/useIdSet'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage, withMinimumDuration } from '@/utils/operation'

function accountUpstreamErrorMessage(reason: AccountUpstream['lastError']): string {
  if (!reason)
    return ''
  return {
    unauthorized: t('accounts.upstream.unauthorized'),
    sharing_disabled: t('accounts.upstream.sharingDisabled'),
    unsupported: t('accounts.upstream.unsupported'),
    rate_limited: t('accounts.upstream.rateLimited'),
    invalid_response: t('accounts.upstream.invalidResponse'),
    unavailable: t('accounts.upstream.unavailable'),
  }[reason]
}

export function useAccountMutations(options: {
  accounts: Ref<Account[]>
  selectedIds: Ref<Set<string>>
  selectedAccountsById: ReadonlyMap<string, Account>
  getSelectedAccounts: () => Account[]
  reload: () => Promise<unknown>
  refreshScheduling: (accountIds: string[], enabled: boolean) => Promise<boolean>
  replaceAccount: (account: Account) => Promise<boolean>
}) {
  const loadAccounts = options.reload
  const { downloadJson } = useDownload()
  const showDeleteModal = ref(false)
  const showSingleDeleteModal = ref(false)
  const pendingDeleteAccount = ref<Account | null>(null)
  const deleteCount = ref(0)
  const recoveringAccounts = useIdSet<string>()
  const refreshingAccounts = useIdSet<string>()
  const refreshingQuotaAccounts = useIdSet<string>()
  const downloadingCatalogAccounts = useIdSet<string>()
  const togglingSchedulingAccountIds = shallowReactive(new Set<string>())
  const deletingAccountAction = useAsyncAction()
  const batchDeletingAction = useAsyncAction()
  const exportingAccountsAction = useAsyncAction()
  const recoveringAccountIds = recoveringAccounts.ids
  const refreshingAccountIds = refreshingAccounts.ids
  const refreshingQuotaAccountIds = refreshingQuotaAccounts.ids
  const downloadingCatalogAccountIds = downloadingCatalogAccounts.ids
  const schedulingSelected = computed(() =>
    [...togglingSchedulingAccountIds].some(id => options.selectedIds.value.has(id)),
  )
  const deletingAccount = deletingAccountAction.loading
  const batchDeleting = batchDeletingAction.loading
  const exportingAccounts = exportingAccountsAction.loading
  watch([showDeleteModal, batchDeleting], ([open, busy]) => {
    if (open && !busy)
      deleteCount.value = options.selectedIds.value.size
  })
  const exportDisabledReason = computed(() => {
    if (options.selectedIds.value.size === 0)
      return ''
    for (const id of options.selectedIds.value) {
      const account = options.selectedAccountsById.get(id)
      if (!account)
        return t('accounts.actions.staleSelection')
      if (!account.capabilities.credentialExport)
        return t('accounts.actions.exportUnsupported')
    }
    return ''
  })

  function removeFromSelection(accountIds: string[]) {
    const remaining = new Set(options.selectedIds.value)
    for (const id of accountIds)
      remaining.delete(id)
    options.selectedIds.value = remaining
  }

  function requestDeleteAccount(account: Account) {
    pendingDeleteAccount.value = account
    showSingleDeleteModal.value = true
  }

  async function handleDelete() {
    const account = pendingDeleteAccount.value
    if (deletingAccount.value || !account)
      return

    await deletingAccountAction.run(
      async () => {
        await deleteAccountBatch([account])
        removeFromSelection([account.id])
        showSingleDeleteModal.value = false
        await loadAccounts()
        ZNotification.success({
          message: t('accounts.actions.deleted'),
        })
      },
    )
  }

  async function handleBatchDelete() {
    if (batchDeleting.value || options.selectedIds.value.size === 0)
      return

    let deletedCount = 0
    await batchDeletingAction.run(
      async () => {
        const selected = options.getSelectedAccounts()
        for (const accounts of accountDeletionGroups(selected)) {
          await deleteAccountBatch(accounts, { silent: true })
          deletedCount += accounts.length
          removeFromSelection(accounts.map(account => account.id))
        }
        showDeleteModal.value = false
        await loadAccounts()
        ZNotification.success({
          message: t('accounts.actions.deletedAccountDeletedAccounts', { count: deletedCount }),
        })
      },
      {
        errorText: false,
        onError: (error) => {
          void loadAccounts().catch(() => undefined)
          ZNotification.error({
            message: deletedCount > 0
              ? t('accounts.actions.partialDeletion', {
                  count: deletedCount,
                  value: errorMessage(error, t('common.errors.operation')),
                })
              : errorMessage(error, t('accounts.actions.batchDeletionFailed')),
          })
        },
      },
    )
  }

  async function handleExportAccounts() {
    if (exportingAccounts.value)
      return
    const selected = [...options.selectedIds.value]
    if (selected.length === 0) {
      ZNotification.warning({
        message: t('accounts.actions.exportSelectionRequired'),
      })
      return
    }
    if (exportDisabledReason.value) {
      ZNotification.warning({ message: exportDisabledReason.value })
      return
    }

    await exportingAccountsAction.run(
      async () => {
        const payload = await exportAccounts({
          accountIds: selected.join(','),
          confirm: 'export_sensitive_accounts',
        })
        const { fileName, ...file } = payload
        await downloadJson(file, fileName)
        ZNotification.success({
          message: t('accounts.actions.exported', { count: selected.length }),
        })
      },
      {
        errorText: t('accounts.actions.exportFailed'),
      },
    )
  }

  async function handleDownloadModelCatalog(account: Account) {
    await downloadingCatalogAccounts.run(account.id, async () => {
      try {
        const result = await getAccountModelCatalog({ accountId: account.id })
        const plan = account.planTypeDisplay.trim().replace(/[^\p{L}\p{N}_-]/gu, '_') || 'unknown-plan'
        const name = account.name.trim().replace(/[^\p{L}\p{N}_-]/gu, '_') || 'account'
        await downloadJson(result.catalog, `cpr-model-catalog-${plan}-${name}.json`)
        ZNotification.success({
          message: t('accounts.actions.modelCatalogDownloadedModels', { count: result.modelCount }),
        })
      }
      catch {}
    })
  }

  async function handleRefresh(accountId: string) {
    await refreshingAccounts.run(accountId, async () => {
      try {
        const result = await withMinimumDuration(() =>
          refreshAccount({
            accountId,
          }),
        )
        await loadAccounts()
        if (result.result === 'skipped') {
          ZNotification.warning({ message: result.error || t('accounts.actions.tokenIsBeingRefreshed') })
          return
        }
        if (result.result === 'failed') {
          ZNotification.error({ message: result.error || t('accounts.actions.refreshFailed') })
          return
        }
        ZNotification.success({
          message: t('accounts.actions.tokenRefreshed'),
        })
      }
      catch {}
    })
  }

  async function handleSetScheduling(target: Account | 'selected', enabled: boolean) {
    if (target === 'selected' && options.selectedIds.value.size > MAX_ACCOUNT_BATCH_UPDATE)
      return
    const accountIds = target === 'selected'
      ? [...options.selectedIds.value]
      : [target.id]
    if (!accountIds.length || accountIds.some(id => togglingSchedulingAccountIds.has(id)))
      return

    for (const id of accountIds)
      togglingSchedulingAccountIds.add(id)
    try {
      await batchUpdateAccounts({
        accountIds,
        enabled,
      })
      if (target === 'selected')
        removeFromSelection(accountIds)
      ZNotification.success({
        message: enabled
          ? t('accounts.actions.schedulingIsEnabled', { count: accountIds.length })
          : t('accounts.actions.schedulingIsDisabled', { count: accountIds.length }),
      })
      await options.refreshScheduling(accountIds, enabled)
    }
    catch {}
    finally {
      for (const id of accountIds)
        togglingSchedulingAccountIds.delete(id)
    }
  }

  async function handleRefreshQuota(accountId: string) {
    await refreshingQuotaAccounts.run(accountId, async () => {
      try {
        const result = await withMinimumDuration(() => refreshAccountQuota({ accountId }))
        const remainsVisible = await options.replaceAccount(result.account)
        if (!remainsVisible)
          removeFromSelection([accountId])
        if (result.account.upstream?.lastError) {
          ZNotification.info({
            message: accountUpstreamErrorMessage(result.account.upstream.lastError),
          })
        }
        else {
          ZNotification.success({
            message: t('accounts.actions.quotaRefreshed'),
          })
        }
      }
      catch {
        // 刷新失败也可能清除已撤销的共享内容，回读该账号使提示与额度同步更新
        try {
          const result = await getAccountDetail({ accountId }, { silent: true })
          await options.replaceAccount(result.account)
        }
        catch {}
      }
    })
  }

  async function handleQuotaReset(accountId: string) {
    if (!options.accounts.value.find(account => account.id === accountId)?.capabilities.quotaRefresh)
      return
    try {
      const result = await refreshAccountQuota({ accountId }, { silent: true })
      await options.replaceAccount(result.account)
    }
    catch (error: unknown) {
      ZNotification.warning({
        message: t('accounts.actions.resetRefreshFailed', {
          value: errorMessage(error, t('accounts.actions.refreshQuotaManually')),
        }),
        ...({ duration: 5000 }),
      })
    }
  }

  async function handleRecover(accountId: string) {
    await recoveringAccounts.run(accountId, async () => {
      try {
        const result = await withMinimumDuration(() => recoverAccount({ accountId }))
        const remainsVisible = await options.replaceAccount(result.account)
        if (!remainsVisible)
          removeFromSelection([accountId])
        ZNotification.success({
          message: t('accounts.actions.statusRestored'),
        })
      }
      catch {}
    })
  }

  async function deleteAccountBatch(accounts: Account[], options?: RequestOptions) {
    const account = accounts[0]
    if (!account)
      return
    const payload = {
      provider: account.provider,
      accountIds: accounts.map(account => account.id),
    }
    const result = await deleteAccounts(payload, options)
    if (!result)
      throw new Error(t('accounts.actions.deletionResultUnknown'))
  }

  function accountDeletionGroups(accounts: Account[]) {
    const groups = new Map<string, Account[]>()
    for (const account of accounts) {
      const key = account.provider
      const group = groups.get(key)
      if (group)
        group.push(account)
      else
        groups.set(key, [account])
    }
    return groups.values()
  }

  return {
    showDeleteModal,
    showSingleDeleteModal,
    pendingDeleteAccount,
    deleteCount,
    recoveringAccountIds,
    refreshingAccountIds,
    refreshingQuotaAccountIds,
    downloadingCatalogAccountIds,
    togglingSchedulingAccountIds,
    schedulingSelected,
    deletingAccount,
    batchDeleting,
    exportingAccounts,
    exportDisabledReason,
    requestDeleteAccount,
    handleDelete,
    handleBatchDelete,
    handleExportAccounts,
    handleDownloadModelCatalog,
    handleRecover,
    handleRefresh,
    handleRefreshQuota,
    handleQuotaReset,
    handleSetScheduling,
  }
}
