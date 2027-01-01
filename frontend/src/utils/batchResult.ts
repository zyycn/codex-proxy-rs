import type { BatchResult } from '@/api/types/batch'
import { ApiError } from '@/api/request'
import { t } from '@/i18n'

export function deletionRequestFailure(error: unknown): undefined {
  if (error instanceof ApiError && error.status >= 400 && error.status < 500)
    throw new Error(error.message || t('common.errors.operation'))
  return undefined
}

export function summarizeDeletion(ids: string[], results: BatchResult<unknown>[] | undefined) {
  // 响应无法按提交顺序对应时，不能把可能已删除的项目直接带入重试
  if (!Array.isArray(results) || results.length !== ids.length || results.some(item =>
    item?.status !== 'succeeded' && item?.status !== 'skipped'
    && !(item?.status === 'failed' && Number.isInteger(item.httpStatus) && item.httpStatus >= 400),
  )) {
    return {
      deletedCount: 0,
      deselect: new Set(ids),
      failure: t('common.errors.deletionUnconfirmed'),
      uncertain: true,
    }
  }

  const deselect = new Set<string>()
  let deletedCount = 0
  let failure = ''
  let uncertain = false
  for (const [index, item] of results.entries()) {
    if (item.status === 'succeeded') {
      deselect.add(ids[index])
      deletedCount++
    }
    else if (item.status === 'failed') {
      failure ||= item.message || t('common.errors.operation')
      if (item.httpStatus === 404 || item.httpStatus >= 500)
        deselect.add(ids[index])
      uncertain ||= item.httpStatus >= 500
    }
  }
  if (uncertain)
    failure = t('common.errors.deletionUnconfirmed')
  else if (deletedCount !== ids.length)
    failure ||= t('common.errors.operation')
  return {
    deletedCount,
    deselect,
    failure,
    uncertain,
  }
}
