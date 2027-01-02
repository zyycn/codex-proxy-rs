import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { API_BASE_URL } from '../../constants'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type AccountProfileStatisticsSummary = Contract.AccountProfileStatisticsSummaryView
export type AccountProfileDailyUsage = Contract.AccountProfileDailyUsageView
export type AccountProfileInvocation = Contract.AccountProfileInvocationView
export type AccountProfileActivityInsights = Contract.AccountProfileActivityInsightsView
export type AccountSubscription = Contract.AccountSubscriptionData
export type ProfileActivityCalendar = Contract.ProfileActivityCalendar
export type AccountProfileStatisticsResponse = Contract.AccountProfileStatisticsData
export type AccountPersonalInfoResponse = Contract.AccountPersonalInfoResponse

export function getAccountPersonalInfo(params: Contract.AccountPersonalInfoQuery, options: RequestOptions = {}) {
  return request<AccountPersonalInfoResponse>({
    ...adminRoutes.account_personal_info,
    params,
    ...options,
  })
}

export function accountProfileAvatarUrl(accountId: string, sourceUrl: string) {
  const params = new URLSearchParams({
    accountId,
    version: stableAvatarVersion(sourceUrl),
  } satisfies Contract.AccountProfileAvatarQuery)
  return `${API_BASE_URL}${adminRoutes.account_profile_avatar.url}?${params.toString()}`
}

function stableAvatarVersion(value: string) {
  let hash = 0
  for (const character of value)
    hash = (hash * 33 + (character.codePointAt(0) ?? 0)) % 2_147_483_647
  return hash.toString(36)
}
