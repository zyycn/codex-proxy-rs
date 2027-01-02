import type { Ref } from 'vue'
import type { UsageDateRange } from './useUsageTimeRange'
import type { UsageErrorOrigin, UsageRecordStatus } from '@/api'

import { computed, shallowRef, watch } from 'vue'
import { getUsageRecords } from '@/api'
import { useStablePagedQuery } from '@/composables/useStablePagedQuery'
import { useUsageInsights } from './useUsageInsights'
import { usageTimeRangeParams } from './useUsageTimeRange'

interface UseUsageRecordsTableOptions {
  timeRange: Readonly<Ref<UsageDateRange>>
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
  let analyticsScope: ReturnType<typeof snapshot>
  let tableScope: ReturnType<typeof snapshot>
  let tableFilter = filterParams.value
  const table = useStablePagedQuery({
    tableId: 'usage-records',
    initialPageSize: 10,
    load: (pagination, requestOptions) => getUsageRecords({
      ...pagination,
      ...tableScope,
      ...tableFilter,
      status: options.status.value,
      errorOrigin: options.status.value === 'error' && options.errorOrigin.value !== 'all'
        ? options.errorOrigin.value
        : undefined,
    }, requestOptions),
  })
  const { currentPage, pageSize, loading, items: records, total: totalRecords } = table
  const { loadUsageAnalytics, ...insights } = useUsageInsights(() => analyticsScope)
  const usagePagination = computed(() => ({
    currentPage: currentPage.value,
    pageSize: pageSize.value,
    total: totalRecords.value,
  }))

  function snapshot() {
    return {
      ...usageTimeRangeParams(options.timeRange.value, Date.now()),
      provider: providerQuery.value || undefined,
    }
  }

  function filterChanged() {
    const filter = filterParams.value
    return tableFilter.clientApiKeyName !== filter.clientApiKeyName
      || tableFilter.accountSearch !== filter.accountSearch
      || tableFilter.model !== filter.model
  }

  function reloadTable() {
    tableFilter = filterParams.value
    return table.reloadFromStart()
  }

  async function refreshUsageRecords() {
    // 明细的刷新按钮只推进明细快照，不改变卡片的统计范围。
    const previous = tableScope
    const latest = snapshot()
    tableScope = latest
    if (filterChanged())
      return reloadTable()

    const refreshed = await table.execute(currentPage.value, { background: true })
    // 刷新失败后翻页仍沿用原时间范围，已接管查询的筛选或翻页不回退。
    if (!refreshed && !loading.value && tableScope === latest)
      tableScope = previous
  }

  function handlePageChange(nextPage: number) {
    if (filterChanged()) {
      void reloadTable()
      return
    }
    void table.execute(nextPage)
  }

  function handlePageSizeChange(nextPageSize: number) {
    pageSize.value = nextPageSize
    void reloadTable()
  }

  watch([options.timeRange, providerQuery], () => {
    analyticsScope = snapshot()
    tableScope = analyticsScope
    void reloadTable()
    void loadUsageAnalytics()
  }, { immediate: true })

  watch([options.status, options.errorOrigin], () => {
    void reloadTable()
  })

  watch(filterField, () => {
    filterValue.value = ''
  }, { flush: 'sync' })

  watch(filterParams, (_value, _previous, onCleanup) => {
    const timer = setTimeout(() => {
      if (filterChanged())
        void reloadTable()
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
    refreshUsageRecords,
    handlePageChange,
    handlePageSizeChange,
  }
}
