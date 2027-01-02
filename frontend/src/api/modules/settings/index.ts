import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export * from './backups'
export * from './pricing'
export * from './privacy'
export * from './profiles'
export * from './protection'
export * from './system'

export function detectRequestLocation() {
  return request<Contract.DetectLocationResponse>({
    ...adminRoutes.detect_location,
    timeout: 25000,
  })
}

export type AccountAffinity = Contract.AccountAffinity
export type OverloadWaitAction = Contract.OverloadWaitAction
export type RotationStrategy = Contract.RotationStrategy
export type SmartSchedulingConfig = Contract.SmartSchedulingConfigOutput
export type ResetWindowWeights = SmartSchedulingConfig['resetWindowWeights']
export type QuotaResetConfig = Contract.QuotaResetConfig
export type OpenAiCorrelationScope = Contract.OpenAiCorrelationScope
export type OpenAiRequestCountry = Contract.OpenAiRequestCountry
export type OpenAiWebSocketPoolSettings = Contract.OpenAiWebSocketPoolSettings
export type PromptRewriteRule = Contract.PromptRewriteRuleOutput

export type PromptRewritePreviewResult = Contract.PreviewPromptRewriteResponse

export function previewPromptRewrite(data: Contract.PreviewPromptRewriteBody, options: RequestOptions = {}) {
  return request<PromptRewritePreviewResult>({
    ...adminRoutes.preview_prompt_rewrite,
    data,
    ...options,
  })
}

export type RuntimeSettings = Contract.SettingsResponse
export type ClientArchitecture = Contract.ClientArchitecture
export type ClientDownloadSource = Contract.ClientDownloadSource
export type ClientDownloadPackage = Contract.ClientDownloadPackageView
export type CodexDesktopWindowsDownloads = Contract.CodexDesktopWindowsDownloadsResponse
export type AdminApiKeyStatus = Contract.AdminApiKeyStatusResponse
export type RegeneratedAdminApiKey = Contract.RegenerateAdminApiKeyResponse

export function getSettings(options: RequestOptions = {}) {
  return request<RuntimeSettings>({
    ...adminRoutes.settings,
    ...options,
  })
}

export function updateSettings(data: Contract.UpdateSettingsBody, options: RequestOptions = {}) {
  return request<Contract.UpdateSettingsResponse>({
    ...adminRoutes.update_settings,
    data,
    ...options,
  })
}

export function getAdminApiKeyStatus() {
  return request<AdminApiKeyStatus>({
    ...adminRoutes.admin_api_key_status,
  })
}

export function regenerateAdminApiKey() {
  return request<RegeneratedAdminApiKey>({
    ...adminRoutes.regenerate_admin_api_key,
  })
}

export function deleteAdminApiKey() {
  return request<void>({
    ...adminRoutes.delete_admin_api_key,
  })
}

export function getCodexDesktopWindowsDownloads(data: Contract.CodexDesktopWindowsDownloadsQuery = {}) {
  return request<CodexDesktopWindowsDownloads>({
    ...adminRoutes.codex_desktop_windows_downloads,
    params: data,
  })
}
