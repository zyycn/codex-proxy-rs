import type { OutboundProxyRecord, ProxyBatchResult } from '@/api'
import { countBy } from 'es-toolkit'
import { ApiError, problemMessage } from '@/api/request'
import { t } from '@/i18n'

export type ProxyBatchStatus = 'pending' | 'running' | 'succeeded' | 'failed' | 'error' | 'conflict' | 'busy' | 'unknown' | 'skipped'

export interface ProxyBatchItem {
  key: string
  name: string
  endpoint: string
  status: ProxyBatchStatus
  message: string
  record?: OutboundProxyRecord
}

export function summarizeProxyBatch(items: ProxyBatchItem[]) {
  const counts = countBy(items, item => item.status)
  const skipped = counts.skipped ?? 0
  return {
    completed: items.length - (counts.pending ?? 0) - (counts.running ?? 0) - skipped,
    succeeded: counts.succeeded ?? 0,
    failed: counts.failed ?? 0,
    attention: (counts.error ?? 0) + (counts.conflict ?? 0) + (counts.busy ?? 0) + (counts.unknown ?? 0),
    skipped,
  }
}

export function summarizeProxyTests(items: ProxyBatchItem[]) {
  return {
    ...summarizeProxyBatch(items),
    locationPending: items.filter(item => item.status === 'succeeded' && item.record?.lastTest?.location.status !== 'detected').length,
  }
}

export class ProxyTestBusyError extends Error {}

interface ProxyFailure {
  status: ProxyBatchStatus
  message: string
}

function proxyHttpFailure(status?: number, message?: string): ProxyFailure {
  if (!status || !message || status >= 500 || status === 408) {
    return {
      status: 'unknown',
      message: t('proxies.batchTest.resultUnknown'),
    }
  }
  if (status === 409)
    return { status: 'conflict', message }
  if (status === 429)
    return { status: 'busy', message }
  return { status: 'error', message }
}

export function proxyRequestFailure(error: unknown): ProxyFailure {
  if (error instanceof ProxyTestBusyError)
    return { status: 'busy', message: error.message }
  return error instanceof ApiError && (error.kind === 'api' || error.kind === 'http')
    ? proxyHttpFailure(error.status, error.message)
    : proxyHttpFailure()
}

export function proxyBatchFailure(result: ProxyBatchResult<unknown> | undefined): ProxyFailure {
  if (result?.status === 'skipped') {
    return {
      status: 'skipped',
      message: t('proxies.batchTest.skippedAfterFailure'),
    }
  }
  return result?.status === 'failed' && result.problem
    ? proxyHttpFailure(result.problem.status, problemMessage(result.problem))
    : proxyHttpFailure()
}

export function proxyResultData<T>(result: ProxyBatchResult<T> | undefined): T {
  if (result?.status === 'succeeded')
    return result.data
  throw new Error(proxyBatchFailure(result).message)
}
