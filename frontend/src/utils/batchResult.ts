import type { BatchResult } from '@/api/types/batch'
import { ApiError, problemMessage } from '@/api/request'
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
    && !(item?.status === 'failed' && Number.isInteger(item.problem?.status) && item.problem.status >= 400),
  )) {
    return {
      deletedCount: 0,
      deselect: new Set(ids),
      failure: t('common.errors.deletionUnconfirmed'),
      details: [],
      uncertain: true,
    }
  }

  const deselect = new Set<string>()
  let deletedCount = 0
  let failure = ''
  const details: string[] = []
  let uncertain = false
  for (const [index, item] of results.entries()) {
    if (item.status === 'succeeded') {
      deselect.add(ids[index])
      deletedCount++
      continue
    }
    const message = item.status === 'skipped'
      ? t('common.batch.skipped')
      : problemMessage(item.problem)
    if (ids.length > 1)
      details.push(`${ids[index]} · ${message}`)
    if (item.status === 'failed') {
      failure ||= message
      if (item.problem.status === 404 || item.problem.status >= 500)
        deselect.add(ids[index])
      uncertain ||= item.problem.status >= 500
    }
  }
  if (uncertain)
    failure = t('common.errors.deletionUnconfirmed')
  else if (details.length)
    failure = t('common.batch.deletionSummary', { deleted: deletedCount, total: ids.length })
  else if (deletedCount !== ids.length)
    failure ||= t('common.batch.skipped')
  return {
    deletedCount,
    deselect,
    failure,
    details,
    uncertain,
  }
}
