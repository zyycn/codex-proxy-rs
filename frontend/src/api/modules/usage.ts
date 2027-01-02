import type * as Contract from '../generated/admin'
import type { RequestOptions } from '../request'
import { API_BASE_URL } from '../constants'
import { adminRoutes } from '../generated/admin'
import request from '../request'

export type UsageTokenDetails = Contract.TokenDetailsView
export type UsageCost = Contract.CostView
export type UsageCostCoverage = Contract.CostCoverageView
export type UsageBilling = Contract.BillingView
export type UsageLatencyDetails = Contract.UsageLatencyDetailsView
export type UsageRecordMetadata = Contract.UsageRecordView['metadata']
export type UsageRecordStatus = Contract.UsageRecordKind
export type UsageErrorOrigin = Contract.UsageErrorOrigin
export type UsageErrorFacts = Pick<Contract.UsageRecordView, 'errorOrigin' | 'errorCode' | 'errorKind' | 'websocketCloseCode'
  | 'retryAfterMs' | 'continuationUnavailableReason' | 'upstreamConnectionExitReason' | 'recovered'>

export type UsageListRecord = Contract.UsageListRecordView
export type UsageRecord = Contract.UsageRecordView
export type UsageAttempt = Contract.UsageAttemptView
export type ReplaySample = Contract.ReplaySampleView
export type ReplayDiagnosis = Contract.ReplayView
export type UsagePluginTrace = Contract.PluginTraceView
export type UsagePluginCall = Extract<UsagePluginTrace['entries'][number], { kind: 'call' }>
export type UsageRecordDetail = Contract.UsageRecordDetailResponse
export type UsageRecordsResponse = Contract.UsageRecordsResponse
export type UsageSummaryResponse = Contract.UsageRecordsSummaryResponse

export type UsageOverviewHealthPoint = Contract.OverviewHealthPointView
export type UsageOverviewHealth = Contract.OverviewHealthView
export type UsageOverviewLoad = Contract.OverviewLoadView
export type UsageOverviewPerformanceMetrics = Omit<Contract.OverviewPerformanceView, 'points'>
export type UsageOverviewPerformancePoint = Contract.OverviewPerformancePointView
export type UsageOverviewPerformance = Contract.OverviewPerformanceView
export type UsageOverviewCostPoint = Contract.OverviewCostPointView
export type UsageOverviewCost = Contract.OverviewCostView
export type UsageInsightsOverviewResponse = Contract.UsageInsightsOverviewResponse
export type UsagePerformanceMetric = Contract.UsagePerformanceQuery['metric']
export type UsageCostMetric = Contract.UsageCostQuery['metric']
export type UsageMetricResponse<M extends Contract.UsageMetricView['metric']> = Extract<Contract.UsageMetricView, { metric: M }>
export type UsageDiagnosticItem = Contract.DiagnosticItemView
export type UsageDiagnosticsResponse = Contract.UsageInsightsDiagnosticsResponse

// 页面一次只提交一种时间范围，分页与筛选沿用同一锚点
type UsageRangeQuery<Query> = Query & (
  | { period: 'today' | '7d' | '30d', asOf: number, startTime?: never, endTime?: never }
  | { startTime: string, endTime: string, period?: never, asOf?: never }
)

type UsagePageQuery = UsageRangeQuery<Contract.UsageRecordsQuery> & {
  currentPage: number
  pageSize: number
}

type UsageDiagnosticsQuery = UsageRangeQuery<Contract.UsageInsightsDiagnosticsQuery> & { dimension: string }
type DiagnosticsDownloadParams = Contract.ExportDiagnosticsQuery & ({ requestId: string } | { errorId: string })

export function getUsageRecords(data: UsagePageQuery, options: RequestOptions = {}) {
  return request<UsageRecordsResponse>({
    ...adminRoutes.usage_records,
    params: data,
    ...options,
  })
}

export function getUsageRecordDetail(data: Contract.UsageRecordDetailQuery, options: RequestOptions = {}) {
  return request<UsageRecordDetail>({
    ...adminRoutes.usage_record_detail,
    params: data,
    ...options,
  })
}

export function getUsageRecordSummary(data: UsageRangeQuery<Contract.UsageRecordsSummaryQuery>, options: RequestOptions = {}) {
  return request<UsageSummaryResponse>({
    ...adminRoutes.usage_records_summary,
    params: data,
    ...options,
  })
}

export function getUsageRecordInsightsOverview(data: UsageRangeQuery<Contract.UsageInsightsOverviewQuery>, options: RequestOptions = {}) {
  return request<UsageInsightsOverviewResponse>({
    ...adminRoutes.usage_insights_overview,
    params: data,
    ...options,
  })
}

export function getUsageRecordInsightsDiagnostics(data: UsageDiagnosticsQuery, options: RequestOptions = {}) {
  return request<UsageDiagnosticsResponse>({
    ...adminRoutes.usage_insights_diagnostics,
    params: data,
    ...options,
  })
}

export function getUsageHealth(data: UsageRangeQuery<Contract.UsageHealthQuery>, options: RequestOptions = {}) {
  return request<UsageMetricResponse<'health'>>({
    ...adminRoutes.usage_health,
    params: data,
    ...options,
  })
}

export function getUsagePerformance<M extends UsagePerformanceMetric>(data: UsageRangeQuery<Contract.UsagePerformanceQuery> & { metric: M }, options: RequestOptions = {}) {
  return request<UsageMetricResponse<M>>({
    ...adminRoutes.usage_performance,
    params: data,
    ...options,
  })
}

export function getUsageCost<M extends UsageCostMetric>(data: UsageRangeQuery<Contract.UsageCostQuery> & { metric: M }, options: RequestOptions = {}) {
  return request<UsageMetricResponse<M>>({
    ...adminRoutes.usage_cost,
    params: data,
    ...options,
  })
}

export function getDiagnosticsDownloadUrl(data: DiagnosticsDownloadParams) {
  return `${API_BASE_URL}${adminRoutes.export_diagnostics.url}?${new URLSearchParams(data)}`
}
