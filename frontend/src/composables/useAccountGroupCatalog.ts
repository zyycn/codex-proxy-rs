import type { AccountGroupRef } from '@/api'

import { onMounted, shallowRef } from 'vue'
import { getAccountGroupOptions } from '@/api'
import { useRequestState } from './useRequestState'

export function useAccountGroupCatalog(options: { immediate?: boolean, onError?: (error: unknown) => void } = {}) {
  const groups = shallowRef<AccountGroupRef[]>([])
  const request = useRequestState(options.onError)
  const { loading } = request

  async function loadGroups() {
    const requestId = request.start()
    const requestOptions = {
      signal: request.signal,
      silent: Boolean(options.onError),
    }
    try {
      const first = await getAccountGroupOptions({ page: 1, pageSize: 200 }, requestOptions)
      if (!request.isCurrent(requestId))
        return []
      const items = [...first.items]
      for (let page = 2; page <= first.page.totalPages; page += 1) {
        const result = await getAccountGroupOptions({ page, pageSize: first.page.pageSize }, requestOptions)
        if (!request.isCurrent(requestId))
          return []
        items.push(...result.items)
      }
      groups.value = items
      return items
    }
    catch (error) {
      request.fail(requestId, error)
      return []
    }
    finally {
      request.finish(requestId)
    }
  }

  if (options.immediate !== false) {
    onMounted(() => {
      void loadGroups()
    })
  }

  return {
    groups,
    loading,
    error: request.error,
    invalidate: request.invalidate,
    loadGroups,
  }
}
