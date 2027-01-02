import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type AccountQuotaForecast = Contract.AccountQuotaForecastView
export type AccountQuotaForecastResponse = Contract.AccountQuotaForecastResponse
export type AccountQuotaResponse = Contract.AccountQuotaResponse

export function getAccountQuotaForecast(params: Contract.AccountQuotaForecastQuery, options: RequestOptions = {}) {
  return request<AccountQuotaForecastResponse>({
    ...adminRoutes.account_quota_forecast,
    params,
    ...options,
  })
}

export function getAccountQuota(params: Contract.AccountQuotaQuery, options: RequestOptions = {}) {
  return request<AccountQuotaResponse>({
    ...adminRoutes.account_quota,
    params,
    ...options,
  })
}

export function refreshAccountQuota(data: Contract.RefreshAccountQuotaBody, options: RequestOptions = {}) {
  return request<Contract.RefreshAccountQuotaResponse>({
    ...adminRoutes.refresh_account_quota,
    data,
    ...options,
  })
}
