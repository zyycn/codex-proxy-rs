import { computed, shallowRef, watch } from 'vue'
import { getProxyAccounts, MAX_ACCOUNT_BATCH_UPDATE, removeProxyAccounts } from '@/api'
import { usePagedQuery } from '@/composables/usePagedQuery'
import { useRequestState } from '@/composables/useRequestState'
import { useTableSelection } from '@/composables/useTableSelection'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { useProxySearch } from '../../composables/useProxySearch'

export function useProxyAccounts(options: {
  isOpen: () => boolean
  proxyId: () => string | undefined
  onRemoved: () => void
}) {
  const search = shallowRef('')
  const removal = useRequestState()
  const selection = useTableSelection()
  const tooManySelected = computed(() => selection.selectedIds.value.size > MAX_ACCOUNT_BATCH_UPDATE)
  const query = usePagedQuery({
    initialPageSize: 20,
    load: (pagination, requestOptions) => getProxyAccounts({
      ...pagination,
      proxyId: options.proxyId() ?? '',
      search: search.value.trim() || undefined,
    }, requestOptions),
  })
  const { resetSearch } = useProxySearch(search, () => {
    if (options.isOpen() && options.proxyId())
      void query.reloadFromStart()
  })
  const pagination = computed(() => ({
    currentPage: query.page.value,
    pageSize: query.pageSize.value,
    total: query.total.value,
  }))

  function setPage(page: number) {
    if (!options.isOpen() || !options.proxyId())
      return
    void query.execute({ page })
  }

  function setPageSize(size: number) {
    if (options.isOpen() && options.proxyId())
      void query.execute({ page: 1, pageSize: size })
  }

  function reloadAccounts() {
    if (options.isOpen() && options.proxyId())
      return query.execute()
  }

  async function removeAccounts(accountIds: string[]) {
    const proxyId = options.proxyId()
    if (!proxyId || !options.isOpen() || !accountIds.length || accountIds.length > MAX_ACCOUNT_BATCH_UPDATE || removal.loading.value)
      return false
    const requestId = removal.start()
    try {
      // 一次提交整批，服务端原子校验绑定；冲突或请求中断后先回读再确认。
      try {
        await removeProxyAccounts({ proxyId, accountIds }, { signal: removal.signal })
      }
      catch {
        if (!removal.isCurrent(requestId))
          return false
        selection.selectedIds.value = new Set()
        options.onRemoved()
        await query.execute()
        return removal.isCurrent(requestId)
      }
      if (!removal.isCurrent(requestId))
        return false

      const removed = new Set(accountIds)
      selection.selectedIds.value = new Set([...selection.selectedIds.value].filter(id => !removed.has(id)))
      query.invalidate()
      query.items.value = query.items.value.filter(account => !removed.has(account.id))
      query.total.value = Math.max(0, query.total.value - removed.size)
      options.onRemoved()
      ZNotification.success({
        message: accountIds.length > 1
          ? t('proxies.accounts.unlinkSummary', { count: accountIds.length })
          : t('proxies.accounts.removed'),
      })
      await query.execute()
      return removal.isCurrent(requestId)
    }
    finally {
      removal.finish(requestId)
    }
  }

  watch(search, () => {
    selection.selectedIds.value = new Set()
  })

  watch([options.isOpen, options.proxyId], () => {
    removal.invalidate()
    selection.selectedIds.value = new Set()
    // 关闭或切换代理后丢弃旧请求，避免上一条代理的账号覆盖新列表。
    query.invalidate({
      resetLoading: options.isOpen(),
    })
    if (!options.isOpen())
      return
    resetSearch()
    if (options.proxyId()) {
      void query.reloadFromStart()
    }
    else {
      query.items.value = []
      query.total.value = 0
    }
  }, { immediate: true, flush: 'sync' })

  return {
    accounts: query.items,
    loading: query.loading,
    error: query.error,
    pagination,
    search,
    setPage,
    setPageSize,
    ...selection,
    tooManySelected,
    maximumAccounts: MAX_ACCOUNT_BATCH_UPDATE,
    removing: removal.loading,
    removeAccounts,
    reloadAccounts,
  }
}
