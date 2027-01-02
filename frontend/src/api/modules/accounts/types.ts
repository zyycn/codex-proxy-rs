import type * as Contract from '../../generated/admin'

export type Account = Contract.AccountView
export type AccountStatus = Contract.AccountStatus
export type AccountErrorReason = Contract.AccountErrorReason
export type AccountQuotaWindow = Contract.AccountQuotaWindowView
export type AccountQuotaCredits = Contract.AccountQuotaCreditsView
export type AccountProtectionRule = Contract.AccountProtectionMatch
export type AccountQuota = Contract.AccountQuotaView
export type AccountCurrencyCost = Contract.CurrencyCostView
export type AccountModelUsage = Contract.ModelUsageView
export type AccountUsage = Contract.AccountUsageView
export type AccountModelAccess = Contract.AccountModelAccess
export type AccountQuotaBucketSettings = Contract.QuotaBucketSettings
export type DaybreakTier = NonNullable<Account['daybreak']>[number]
export type AccountProxySummary = Contract.AccountProxySummary
export type AccountUpstream = Contract.AccountUpstreamInfoView
export type AccountCapabilities = Contract.AccountCapabilitiesView
export type AccountRefreshResponse = Contract.RefreshAccountResponse
