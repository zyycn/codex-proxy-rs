import type { ApiKeyOption } from '@/api'
import { shallowRef } from 'vue'
import { getApiKeyOptions } from '@/api'
import { t } from '@/i18n'
import { useRequestState } from './useRequestState'

export function useApiKeyCatalog(onError?: (error: unknown) => void) {
  const keys = shallowRef<ApiKeyOption[]>([])
  const request = useRequestState(onError)

  async function loadKeys(groupId?: string) {
    const id = request.start()
    const options = {
      signal: request.signal,
      silent: Boolean(onError),
    }
    keys.value = []
    try {
      const items: ApiKeyOption[] = []
      const seen = new Set<string>()
      let cursor: string | undefined
      do {
        const result = await getApiKeyOptions({ groupId, limit: 200, cursor }, options)
        if (!request.isCurrent(id))
          return
        items.push(...result.items)
        cursor = result.nextCursor ?? undefined
        if (cursor) {
          if (seen.has(cursor))
            throw new Error(t('keys.repeatedCursor'))
          seen.add(cursor)
        }
      } while (cursor)
      // 任一页失败时都不能用部分结果替代分组计数或已有绑定
      keys.value = items
    }
    catch (error) {
      request.fail(id, error)
    }
    finally {
      request.finish(id)
    }
  }

  return {
    keys,
    loading: request.loading,
    error: request.error,
    loadKeys,
    invalidate: request.invalidate,
  }
}
