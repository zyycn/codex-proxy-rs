import type { TableSort } from '@codex-proxy/ui'
import { refDebounced } from '@vueuse/core'
import { computed, onMounted, shallowRef, watch } from 'vue'
import { getApiKeys } from '@/api'
import { useStablePagedQuery } from '@/composables/useStablePagedQuery'
import { useTableSort } from '@/composables/useTableSort'
import { apiKeyColumns } from '../constants'

export function useApiKeysQuery() {
  const searchQuery = shallowRef('')
  const search = refDebounced(searchQuery, 250)
  const sort = useTableSort(apiKeyColumns, 'api-keys')
  // 游标按页连续取得，第一页不传游标
  const cursors: (string | undefined)[] = [undefined]
  const table = useStablePagedQuery({
    tableId: 'api-keys',
    initialPageSize: 20,
    async load({ currentPage, pageSize }, options) {
      const query = {
        limit: pageSize,
        search: search.value.trim() || undefined,
        sortBy: sort.value?.key,
        sortDirection: sort.value?.direction,
      }

      for (let page = Math.min(currentPage, cursors.length); ; page++) {
        const result = await getApiKeys({
          ...query,
          cursor: cursors[page - 1],
        }, options)
        options.signal?.throwIfAborted()

        // 当前页边界变化后，后续页的旧游标不再对应这次查询
        if (cursors[page] !== (result.nextCursor ?? undefined)) {
          cursors.length = page
          if (result.nextCursor)
            cursors.push(result.nextCursor)
        }

        if (page >= currentPage || !result.nextCursor) {
          return {
            items: result.items,
            total: result.total,
            currentPage: page,
            pageSize,
          }
        }
      }
    },
  })

  const apiKeyPagination = computed(() => ({
    currentPage: table.currentPage.value,
    pageSize: table.pageSize.value,
    total: table.total.value,
  }))

  function reloadFromStart() {
    cursors.length = 1
    return table.reloadFromStart()
  }

  function handlePageSizeChange(nextPageSize: number) {
    table.pageSize.value = nextPageSize
    void reloadFromStart()
  }

  function handleSortChange(nextSort: TableSort | undefined) {
    sort.value = nextSort
    void reloadFromStart()
  }

  watch(search, () => void reloadFromStart())

  onMounted(() => {
    void table.execute()
  })

  return {
    loading: table.loading,
    apiKeys: table.items,
    loadApiKeys: reloadFromStart,
    searchQuery,
    sort,
    apiKeyPagination,
    handlePageChange: table.execute,
    handlePageSizeChange,
    handleSortChange,
  }
}
