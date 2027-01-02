import type * as Contract from '../generated/admin'
import type { RequestOptions } from '../request'
import { adminRoutes } from '../generated/admin'
import request from '../request'

export type DashboardTrendKind = Contract.TrendKind
export type DashboardHealthStatus = Contract.HealthStatusView
export type DashboardTrendPoint = Contract.TrendPointView
export type DashboardTrendMetric = Contract.TrendMetric
export type DashboardTrendSummaryItem = Contract.TrendSummaryView
export type DashboardTrendResponse = Contract.DashboardTrendResponse
export type DashboardCards = Contract.DashboardCardsView
export type DashboardHealthTimelinePoint = Contract.HealthTimelinePointView
export type DashboardHealthTimeline = Contract.HealthTimelineView
export type DashboardWireProfile = Contract.DashboardWireProfileView
export type DashboardAccountRequestBucket = Contract.RequestBucketView
export type DashboardAccountUsage = Contract.DashboardAccountUsageView
export type DashboardPoolSummary = Contract.DashboardPoolSummaryView
export type DashboardCapacityInfo = Contract.DashboardCapacityInfoView
export type DashboardSummaryResponse = Contract.DashboardSummaryResponse

interface DashboardQuery {
  period: 'today'
  asOf: number
  kind: DashboardTrendKind
}

export function getDashboardSummary(data: Contract.DashboardSummaryQuery & DashboardQuery, options: RequestOptions = {}) {
  return request<DashboardSummaryResponse>({
    ...adminRoutes.dashboard_summary,
    params: data,
    ...options,
  })
}

export function getDashboardTrend(data: Contract.DashboardTrendQuery & DashboardQuery, options: RequestOptions = {}) {
  return request<DashboardTrendResponse>({
    ...adminRoutes.dashboard_trend,
    params: data,
    ...options,
  })
}
