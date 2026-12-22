import type { OutboundProxyRecord, ProxyBatchResult } from '@/api'
import { countBy } from 'es-toolkit'
import { ApiError } from '@/api/request'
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
  stop: boolean
}

function proxyHttpFailure(status: number, message: string): ProxyFailure {
  if (status >= 500) {
    return {
      status: 'unknown',
      message: t('proxies.batchTest.interrupted'),
      stop: true,
    }
  }
  if (status === 409)
    return { status: 'conflict', message, stop: false }
  if (status === 429)
    return { status: 'busy', message, stop: false }
  return { status: 'error', message, stop: status === 401 || status === 403 }
}

export function proxyRequestFailure(error: unknown): ProxyFailure {
  if (error instanceof ProxyTestBusyError)
    return { status: 'busy', message: error.message, stop: false }
  if (!(error instanceof ApiError)) {
    return {
      status: 'unknown',
      message: t('proxies.batchTest.resultUnknown'),
      stop: true,
    }
  }
  if (error.kind === 'timeout' || error.kind === 'network' || error.kind === 'cancelled') {
    return {
      status: 'unknown',
      message: t('proxies.batchTest.interrupted'),
      stop: true,
    }
  }
  return proxyHttpFailure(error.status, error.message)
}

export function proxyBatchFailure(result: ProxyBatchResult<unknown> | undefined) {
  if (result?.status === 'skipped') {
    return {
      status: 'skipped' as const,
      message: t('proxies.batchTest.skippedAfterFailure'),
      stop: true,
    }
  }
  return result?.status === 'failed'
    ? proxyHttpFailure(result.httpStatus, result.message)
    : proxyRequestFailure(undefined)
}

export function proxyResultData<T>(result: ProxyBatchResult<T> | undefined): T {
  if (result?.status === 'succeeded')
    return result.data
  throw new Error(proxyBatchFailure(result).message)
}
