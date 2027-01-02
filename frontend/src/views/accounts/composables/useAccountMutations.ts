import type { Ref } from 'vue'
import type { Account, AccountUpstream } from '@/api'
import { computed, shallowReactive } from 'vue'
import {
  batchUpdateAccounts,
  deleteAccounts,
  exportAccounts,
  getAccountDetail,
  getAccountModelCatalog,
  MAX_ACCOUNT_BATCH_DELETE,
  MAX_ACCOUNT_BATCH_UPDATE,
  MAX_ACCOUNT_EXPORT,
  recoverAccount,
  refreshAccount,
  refreshAccountQuota,
} from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useDeleteConfirmation } from '@/composables/useDeleteConfirmation'
import { useDownload } from '@/composables/useDownload'
import { useIdSet } from '@/composables/useIdSet'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { checkBatchSelection } from '@/utils/batchSelection'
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
  reload: () => Promise<unknown>
  refreshScheduling: (accountIds: string[], enabled: boolean) => Promise<boolean>
  replaceAccount: (account: Account) => Promise<boolean>
}) {
  const loadAccounts = options.reload
  const { downloadJson } = useDownload()
  const recoveringAccounts = useIdSet<string>()
  const refreshingAccounts = useIdSet<string>()
  const refreshingQuotaAccounts = useIdSet<string>()
  const downloadingCatalogAccounts = useIdSet<string>()
  const togglingSchedulingAccountIds = shallowReactive(new Set<string>())
  const exportingAccountsAction = useAsyncAction()
  const recoveringAccountIds = recoveringAccounts.ids
  const refreshingAccountIds = refreshingAccounts.ids
  const refreshingQuotaAccountIds = refreshingQuotaAccounts.ids
  const downloadingCatalogAccountIds = downloadingCatalogAccounts.ids
  const schedulingSelected = computed(() =>
    [...togglingSchedulingAccountIds].some(id => options.selectedIds.value.has(id)),
  )
  const schedulingDisabledReason = computed(() => {
    for (const id of options.selectedIds.value) {
      const account = options.selectedAccountsById.get(id)
      if (!account)
        return t('accounts.actions.staleSelection')
      if (account.outboundProxySummary?.requestsBlocked)
        return t('accounts.actions.batchProxySchedulingBlocked')
    }
    return undefined
  })
  const exportingAccounts = exportingAccountsAction.loading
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

  const deletion = useDeleteConfirmation<Account>({
    selectedIds: options.selectedIds,
    limit: MAX_ACCOUNT_BATCH_DELETE,
    submit: (ids, single) => {
      const items = ids.map((accountId) => {
        const account = single ?? options.selectedAccountsById.get(accountId)
        if (!account)
          throw new Error(t('accounts.actions.staleAccount', { id: accountId }))
        return { provider: account.provider, accountId }
      })
      return deleteAccounts(items, { silent: true })
    },
    reload: loadAccounts,
    success: (count, single) => single
      ? t('accounts.actions.deleted')
      : t('accounts.actions.deletedAccountDeletedAccounts', { count }),
  })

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
    if (!checkBatchSelection(selected.length, MAX_ACCOUNT_EXPORT))
      return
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
        // 当前契约只返回账号。旧响应可能在成功正文中报告刷新未完成。
        if ('result' in result) {
          const error = 'error' in result && typeof result.error === 'string' && result.error
          if (result.result === 'skipped') {
            ZNotification.warning({ message: error || t('accounts.actions.tokenIsBeingRefreshed') })
            return
          }
          if (result.result === 'failed') {
            ZNotification.error({ message: error || t('accounts.actions.refreshFailed') })
            return
          }
        }
        ZNotification.success({
          message: t('accounts.actions.tokenRefreshed'),
        })
      }
      catch {}
    })
  }

  async function handleSetScheduling(target: Account | 'selected', enabled: boolean) {
    if (target === 'selected') {
      if (options.selectedIds.value.size > MAX_ACCOUNT_BATCH_UPDATE || schedulingDisabledReason.value)
        return
    }
    else if (target.outboundProxySummary?.requestsBlocked) {
      return
    }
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
        const result = await refreshAccountQuota({ accountId })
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
    const account = options.accounts.value.find(account => account.id === accountId)
    if (!account?.capabilities.quotaRefresh || account.outboundProxySummary?.requestsBlocked)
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

  async function handleRecover(account: Account) {
    // 手动停用时，重置状态会重新启用调度
    if (!account.enabled && account.outboundProxySummary?.requestsBlocked)
      return
    const accountId = account.id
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

  return {
    ...deletion,
    recoveringAccountIds,
    refreshingAccountIds,
    refreshingQuotaAccountIds,
    downloadingCatalogAccountIds,
    togglingSchedulingAccountIds,
    schedulingSelected,
    schedulingDisabledReason,
    exportingAccounts,
    exportDisabledReason,
    handleExportAccounts,
    handleDownloadModelCatalog,
    handleRecover,
    handleRefresh,
    handleRefreshQuota,
    handleQuotaReset,
    handleSetScheduling,
  }
}
