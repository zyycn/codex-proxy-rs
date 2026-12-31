import type { SchedulePageLoader } from './model'
import type { ScheduleScope } from '@/api'
import { refDebounced } from '@vueuse/core'
import { shallowRef, watch } from 'vue'
import { usePagedQuery } from '@/composables/usePagedQuery'

export function useAccountPages(loadPage: SchedulePageLoader, scope: () => ScheduleScope, initialPageSize: number, group = () => '') {
  const search = shallowRef('')
  const query = refDebounced(search, 180)
  const pager = usePagedQuery({
    initialPageSize,
    load: async (params, { signal }) => {
      const result = await loadPage({
        ...params,
        scope: scope(),
        search: query.value,
        groupId: group(),
        includeSummary: scope() === 'roster',
      }, signal)
      return {
        items: result.items,
        page: {
          ...params,
          total: result.total,
          totalPages: Math.ceil(result.total / params.pageSize),
        },
      }
    },
  })
  function retry() {
    if (pager.error.value && search.value === query.value)
      void pager.execute()
  }
  watch([scope, query, group], () => void pager.reloadFromStart())
  void pager.execute()
  return { ...pager, search, retry }
}
