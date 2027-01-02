import type * as Contract from '../generated/admin'
import type { RequestOptions } from '../request'
import { adminRoutes } from '../generated/admin'
import request from '../request'

export type KeyUsageConfig = Contract.KeyUsageConfigResponse
export type KeyUsageOverview = Contract.KeyUsageOverviewResponse
export type KeyUsageMetrics = KeyUsageOverview['summary']
export type KeyUsageBudget = KeyUsageOverview['key']
export type KeyUsageTrendPoint = KeyUsageOverview['trend'][number]
export type KeyUsageRecordKind = Contract.UsageRecordKind
export type KeyUsagePage = Contract.KeyUsageRecordsResponse
export type KeyUsageRecord = KeyUsagePage['items'][number]

export type KeyUsageQuery = Contract.KeyUsageOverviewQuery & {
  period: 'today' | '7d' | '30d'
  asOf: number
  startTime?: never
  endTime?: never
}

type KeyUsageRecordsQuery = Contract.KeyUsageRecordsQuery & KeyUsageQuery & {
  kind: KeyUsageRecordKind
  currentPage: number
  pageSize: number
}

export function getKeyUsageOverview(data: KeyUsageQuery, options: RequestOptions = {}) {
  return request<KeyUsageOverview>({
    ...adminRoutes.key_usage_overview,
    params: data,
    ...options,
  })
}

export function getKeyUsageConfig(options: RequestOptions = {}) {
  return request<KeyUsageConfig>({
    ...adminRoutes.key_usage_config,
    ...options,
  })
}

export function getKeyUsageRecords(data: KeyUsageRecordsQuery, options: RequestOptions = {}) {
  return request<KeyUsagePage>({
    ...adminRoutes.key_usage_records,
    params: data,
    ...options,
  })
}
