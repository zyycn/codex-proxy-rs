import type { RequestOptions } from '@/api/request'
import { shallowRef } from 'vue'

import { useRequestState } from './useRequestState'
import { useTablePageSize } from './useTablePageSize'

interface PageResult {
  items: unknown[]
  currentPage: number
  pageSize: number
  total: number
}

interface PageRequest {
  currentPage: number
  pageSize: number
}

export function useStablePagedQuery<Result extends PageResult>(options: {
  tableId: string
  initialPageSize: number
  load: (pagination: PageRequest, options: RequestOptions) => Promise<Result>
}) {
  const currentPage = shallowRef(1)
  const confirmedPageSize = useTablePageSize(options.tableId, options.initialPageSize)
  const pageSize = shallowRef(confirmedPageSize.value)
  const total = shallowRef(0)
  const items = shallowRef<Result['items'][number][]>([])
  const request = useRequestState()
  const { loading, error } = request
  // 翻页时立即选中目标页，失败或取消时回到当前列表对应的页码
  let confirmedPage = currentPage.value

  function invalidate(options?: Parameters<typeof request.invalidate>[0]) {
    request.invalidate(options)
    currentPage.value = confirmedPage
  }

  async function execute(targetPage = currentPage.value, execution: { silent?: boolean, background?: boolean } = {}) {
    // 手动刷新保留当前列表，同时让请求层正常提示错误。
    const background = execution.background || execution.silent
    const requestId = request.start(background)
    currentPage.value = Math.max(1, targetPage)

    try {
      const result = await options.load({
        currentPage: currentPage.value,
        pageSize: pageSize.value,
      }, { silent: execution.silent, signal: request.signal })
      if (!request.isCurrent(requestId))
        return false

      items.value = result.items
      currentPage.value = result.currentPage
      confirmedPage = result.currentPage
      pageSize.value = result.pageSize
      confirmedPageSize.value = result.pageSize
      total.value = result.total
      error.value = ''
      return true
    }
    catch (cause: unknown) {
      if (request.isCurrent(requestId))
        currentPage.value = confirmedPage
      request.fail(requestId, cause, background)
      return false
    }
    finally {
      request.finish(requestId)
    }
  }

  function reloadFromStart(execution: { silent?: boolean } = {}) {
    // 重新分页后旧记录不再对应当前页，失败时也不能留在新页号下。
    items.value = []
    confirmedPage = 1
    total.value = 0
    return execute(1, execution)
  }

  return {
    currentPage,
    pageSize,
    total,
    items,
    loading,
    error,
    execute,
    reloadFromStart,
    invalidate,
  }
}
