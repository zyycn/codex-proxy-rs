import type { Ref } from 'vue'
import type { UsageTimeRangeParams } from './useUsageTimeRange'
import type { UsageErrorOrigin, UsageRecordStatus } from '@/api'

import { computed, onMounted, shallowRef, watch } from 'vue'
import { getUsageRecords } from '@/api'
import { useStablePagedQuery } from '@/composables/useStablePagedQuery'
import { useUsageInsights } from './useUsageInsights'

interface UseUsageRecordsTableOptions {
  timeRangeParams: Readonly<Ref<UsageTimeRangeParams>>
  latestTimeRangeParams: () => UsageTimeRangeParams
  status: Readonly<Ref<UsageRecordStatus>>
  errorOrigin: Readonly<Ref<UsageErrorOrigin | 'all'>>
}

export type UsageRecordFilterField = 'key' | 'account' | 'model'

export function useUsageRecordsTable(options: UseUsageRecordsTableOptions) {
  const filterField = shallowRef<UsageRecordFilterField>('key')
  const filterValue = shallowRef('')
  const filterParams = computed(() => {
    const value = filterValue.value.trim() || undefined
    return {
      clientApiKeyName: filterField.value === 'key'
        ? value
        : undefined,
      accountSearch: filterField.value === 'account'
        ? value
        : undefined,
      model: filterField.value === 'model'
        ? value
        : undefined,
    }
  })
  const providerQuery = shallowRef('')
  let tableParams = snapshot()
  const table = useStablePagedQuery({
    tableId: 'usage-records',
    initialPageSize: 10,
    load: (pagination, requestOptions) => getUsageRecords({
      ...pagination,
      ...tableParams,
    }, requestOptions),
  })
  const { currentPage, pageSize, loading, items: records, total: totalRecords } = table
  const scopedParams = () => ({
    ...options.timeRangeParams.value,
    ...(providerQuery.value
      ? { provider: providerQuery.value }
      : {}),
  })
  const { loadUsageAnalytics, ...insights } = useUsageInsights(scopedParams)
  const usagePagination = computed(() => ({
    currentPage: currentPage.value,
    pageSize: pageSize.value,
    total: totalRecords.value,
  }))

  function snapshot() {
    return {
      ...options.latestTimeRangeParams(),
      provider: providerQuery.value || undefined,
      ...filterParams.value,
      status: options.status.value,
      errorOrigin: options.status.value === 'error' && options.errorOrigin.value !== 'all'
        ? options.errorOrigin.value
        : undefined,
    }
  }

  function filterChanged() {
    const filter = filterParams.value
    return tableParams.clientApiKeyName !== filter.clientApiKeyName
      || tableParams.accountSearch !== filter.accountSearch
      || tableParams.model !== filter.model
  }

  function reloadLatestTable() {
    tableParams = snapshot()
    return table.reloadFromStart()
  }

  async function loadUsageRecords() {
    await Promise.all([
      reloadLatestTable(),
      loadUsageAnalytics(scopedParams()),
    ])
  }

  async function refreshUsageRecords() {
    if (filterChanged())
      return reloadLatestTable()

    const previous = tableParams
    const latest = snapshot()
    tableParams = latest
    const refreshed = await table.execute(currentPage.value, { background: true })
    // 刷新失败后翻页仍沿用原时间范围，已接管查询的筛选或翻页不回退。
    if (!refreshed && !loading.value && tableParams === latest)
      tableParams = previous
  }

  function handlePageChange(nextPage: number) {
    if (filterChanged()) {
      void reloadLatestTable()
      return
    }
    void table.execute(nextPage)
  }

  function handlePageSizeChange(nextPageSize: number) {
    pageSize.value = nextPageSize
    if (filterChanged()) {
      void reloadLatestTable()
      return
    }
    void table.reloadFromStart()
  }

  onMounted(() => {
    loadUsageRecords()
  })

  watch(providerQuery, () => {
    void loadUsageRecords()
  })

  watch([options.status, options.errorOrigin], () => {
    void reloadLatestTable()
  })

  watch(filterField, () => {
    filterValue.value = ''
  }, { flush: 'sync' })

  watch(filterParams, (_value, _previous, onCleanup) => {
    const timer = setTimeout(() => {
      if (filterChanged())
        void reloadLatestTable()
    }, 250)
    onCleanup(() => clearTimeout(timer))
  })

  return {
    filterField,
    filterValue,
    providerQuery,
    usagePagination,
    loading,
    records,
    ...insights,
    loadUsageRecords,
    refreshUsageRecords,
    handlePageChange,
    handlePageSizeChange,
  }
}
