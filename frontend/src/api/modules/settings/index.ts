import type { RequestOptions } from '../../request'
import type { RequestLocation, RequestLocationDetection } from '../../types/location'
import type { ProviderRequestProfiles, ProviderRequestProfileUpdates } from '../../types/request-profile'
import type { CodexPrivacyPolicy } from './privacy'
import type { AccountErrorProtection, SessionErrorProtection } from './protection'
import request from '../../request'

export * from './backups'
export * from './pricing'
export * from './privacy'
export * from './profiles'
export * from './protection'
export * from './system'

export function detectRequestLocation() {
  return request<RequestLocationDetection>({
    url: '/api/admin/settings/location/detect',
    method: 'POST',
    timeout: 25000,
  })
}

export type AccountAffinity = 'preferred' | 'strict'

export type OverloadWaitAction = 'return_error' | 'switch_account' | 'retry_same_account'

export type RotationStrategy = 'smart' | 'quota_reset_priority' | 'round_robin' | 'sticky'

export interface ResetWindowWeights {
  fiveHour: number
  weekly: number
  monthly: number
}

export interface QuotaResetConfig extends ResetWindowWeights {
  toleranceMinutes: number
}

export interface SmartSchedulingConfig {
  loadWeight: number
  quotaWeight: number
  healthWeight: number
  latencyWeight: number
  resetWeight: number
  queueWeight: number
  resetWindowWeights: ResetWindowWeights
}

export type OpenAiCorrelationScope = 'client_account' | 'client_key'

export type OpenAiRequestCountry
  = | { mode: 'default' | 'passthrough' | 'follow_location' }
    | { mode: 'custom', country: string }

export interface OpenAiWebSocketPoolSettings {
  maxAgeMs: number
  maxConnecting: number
  fastPathBudgetMs: number
  idleTimeoutMs: number
  streamIdleTimeoutMs: number
}

export interface PromptRewriteRule {
  name: string
  providers: string[]
  matchMode: 'prefix' | 'regex'
  pattern: string
  replacement: string
}

export interface PromptRewritePreviewResult {
  matched: boolean
  output: string
}

export function previewPromptRewrite(rule: PromptRewriteRule, text: string, options: RequestOptions = {}) {
  return request<PromptRewritePreviewResult>({
    url: '/api/admin/settings/prompt-rewrite/preview',
    method: 'POST',
    data: { rule, text },
    ...options,
  })
}

export interface RuntimeSettings {
  providerSettings: Record<string, Record<string, unknown>>
  openaiWebsocketPool: OpenAiWebSocketPoolSettings
  configRevision: number
  smartScheduling: SmartSchedulingConfig
  smartSchedulingDefaults: SmartSchedulingConfig
  quotaResetWindowWeights: QuotaResetConfig
  quotaResetWindowWeightsDefaults: QuotaResetConfig
  providerRequestProfiles: ProviderRequestProfiles

  codexPrivacyPolicy: CodexPrivacyPolicy
  openaiRequestSettings: {
    requestCountry: OpenAiRequestCountry
    correlationScope: OpenAiCorrelationScope
    oauthGuardianReviewModel: boolean
    residency: string | null
    accountRoutingOverride: string | null
  }
  requestLocationEnabled: boolean
  requestLocation: RequestLocation
  modelMappings: Record<string, string>
  refreshMarginSeconds: number
  refreshConcurrency: number
  maxConcurrentPerAccount: number
  maxRpmPerAccount: number
  openaiGuardianReservedConcurrency: number
  accountAffinity: AccountAffinity
  migrateSessionOnAccountLoss: boolean
  maxAccountRotations: number
  maxSameAccountRetries: number
  sessionAffinityTtlHours: number
  maxWaitingPerKey: number
  maxWaitingPerAccount: number
  keyQueueTimeoutSeconds: number
  accountQueueTimeoutSeconds: number
  switchAccountOnQueueFailure: boolean
  maxRetryAfterSeconds: number
  overloadWaitAction: OverloadWaitAction
  overloadRetryDelaysSeconds: number[]
  responsesMaxDecompressedBodyBytes: number
  rotationStrategy: RotationStrategy
  requireCodexClient: boolean
  minCodexDesktopVersion: string | null
  minCodexCliVersion: string | null
  usageRetentionDays: number
  opsEventRetentionDays: number
  auditRetentionDays: number
  promptRewriteRules: PromptRewriteRule[]
  accountErrorProtection: AccountErrorProtection
  sessionErrorProtection: SessionErrorProtection
  accountWarmupEnabled: boolean
  accountWarmupCron: string
  accountWarmupModel: string | null
  resetCreditOnLowWeeklyQuota: boolean
  resetCreditAlsoOnExpiry: boolean
  resetCreditLeadMinutes: number
  resetCreditMaxWeeklyRemainingPercent: number | null
  updatedAt: string
  updatedAtDisplay: string
}

export type ClientArchitecture = 'x64' | 'arm64'
export type ClientDownloadSource = 'microsoft_store' | 'official_openai'

export interface ClientDownloadPackage {
  architecture: ClientArchitecture
  source: ClientDownloadSource
  version: string | null
  fileName: string
  sizeBytes: number | null
  downloadUrl: string
  expiresAt: string | null
  expiresAtDisplay: string | null
}

export interface CodexDesktopWindowsDownloads {
  resolvedAt: string
  resolvedAtDisplay: string
  cached: boolean
  warning: string | null
  packages: ClientDownloadPackage[]
}

export interface AdminApiKeyStatus {
  exists: boolean
}

export interface RegeneratedAdminApiKey {
  key: string
}

export interface DeletedAdminApiKey {
  message: string
}

export function getSettings(options: RequestOptions = {}) {
  return request<RuntimeSettings>({
    url: '/api/admin/settings',
    method: 'GET',
    ...options,
  })
}

type UpdateSettingsParam = Omit<RuntimeSettings, 'updatedAt' | 'updatedAtDisplay' | 'smartSchedulingDefaults' | 'quotaResetWindowWeightsDefaults' | 'providerRequestProfiles'> & {
  providerRequestProfiles: ProviderRequestProfileUpdates
}

export function updateSettings(data: UpdateSettingsParam) {
  return request<RuntimeSettings>({
    url: '/api/admin/settings/update',
    method: 'POST',
    data,
  })
}

export function getAdminApiKeyStatus() {
  return request<AdminApiKeyStatus>({
    url: '/api/admin/settings/admin-api-key',
    method: 'GET',
  })
}

export function regenerateAdminApiKey() {
  return request<RegeneratedAdminApiKey>({
    url: '/api/admin/settings/admin-api-key/regenerate',
    method: 'POST',
  })
}

export function deleteAdminApiKey() {
  return request<DeletedAdminApiKey>({
    url: '/api/admin/settings/admin-api-key/delete',
    method: 'POST',
  })
}

interface CodexDesktopWindowsDownloadsParams {
  refresh?: boolean
}

export function getCodexDesktopWindowsDownloads(data: CodexDesktopWindowsDownloadsParams = {}) {
  return request<CodexDesktopWindowsDownloads>({
    url: '/api/admin/settings/client-downloads/codex-desktop/windows',
    method: 'GET',
    params: data,
  })
}
