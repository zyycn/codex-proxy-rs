import type * as Contract from '../generated/admin'
import type { RequestOptions } from '../request'
import { adminRoutes } from '../generated/admin'
import request, { requestBatch, requestOnce } from '../request'

export const MAX_API_KEY_BATCH_SIZE = 1000

export type ApiKeyRoutingScope = Contract.ClientKeyRoutingScope
export type ApiKeyBudgetPeriod = Contract.BudgetResetPeriod
export type ApiKeyBudget = Contract.ClientBudgetView
export type ApiKeyPeerSharing = Contract.ClientPeerSharingOutput
export type ApiKeyValidity = Contract.ClientKeyValidityOutput
export type ApiKey = Contract.ClientKeyView
export type ApiKeyListResponse = Contract.ListClientKeysResponse
export type ApiKeyOption = Contract.ClientKeyOptionView
export type ApiKeyCreateResponse = Contract.CreateClientKeyResponse
export type ApiKeyRevealResponse = Contract.RevealClientKeyResponse
export type ApiKeyMutationResponse = Contract.MutatedClientKeyData
export type ApiKeyWriteParam = Omit<Contract.CreateClientKeyBody, 'providerRequestProfileOverrides' | 'customKey'>

export function getApiKeys(params: Contract.ListClientKeysQuery, options: RequestOptions = {}) {
  return request<ApiKeyListResponse>({
    ...adminRoutes.list_client_keys,
    params,
    ...options,
  })
}

export function getApiKeyOptions(params: Contract.ListClientKeyOptionsQuery, options: RequestOptions = {}) {
  return request<Contract.ListClientKeyOptionsResponse>({
    ...adminRoutes.list_client_key_options,
    params,
    ...options,
  })
}

export function createApiKey(data: Contract.CreateClientKeyBody, options: RequestOptions = {}) {
  return request<ApiKeyCreateResponse>({
    ...adminRoutes.create_client_key,
    data,
    ...options,
  })
}

export type ApiKeyBatchChanges = Omit<Contract.BatchUpdateClientKeysBody, 'ids'>

export function batchUpdateApiKeys(data: Contract.BatchUpdateClientKeysBody, options: RequestOptions = {}) {
  return requestOnce<Contract.BatchUpdateClientKeysResponse>({
    ...adminRoutes.batch_update_client_keys,
    data,
    ...options,
  })
}

export function updateApiKey(data: Contract.UpdateClientKeyBody, options: RequestOptions = {}) {
  return request<Contract.UpdateClientKeyResponse>({
    ...adminRoutes.update_client_key,
    data,
    ...options,
  })
}

export function revealApiKey(params: Contract.RevealClientKeyQuery, options: RequestOptions = {}) {
  return request<ApiKeyRevealResponse>({
    ...adminRoutes.reveal_client_key,
    params,
    ...options,
  })
}

export function deleteApiKeys(ids: Contract.DeleteClientKeysBody, options: RequestOptions = {}) {
  return requestBatch<Contract.ConfigRevisionData>({
    ...adminRoutes.delete_client_keys,
    data: ids,
    ...options,
  })
}

export function resetApiKeyBudget(data: Contract.ResetClientKeyBudgetBody) {
  return request<Contract.ResetClientKeyBudgetResponse>({
    ...adminRoutes.reset_client_key_budget,
    data,
  })
}

export function disableApiKey(data: Contract.DisableClientKeyBody) {
  return request<Contract.DisableClientKeyResponse>({
    ...adminRoutes.disable_client_key,
    data,
  })
}

export function enableApiKey(data: Contract.EnableClientKeyBody) {
  return request<Contract.EnableClientKeyResponse>({
    ...adminRoutes.enable_client_key,
    data,
  })
}

export type KeyUsageMetric = Contract.KeyUsageMetric
export type KeyStatisticsPeriod = NonNullable<Contract.GetKeyStatisticsQuery['period']>
export type KeyUsageTotals = Contract.KeyUsageTotals
export type KeyModelRow = Contract.KeyModelRow
export type KeyStatistics = Contract.GetKeyStatisticsResponse
export type BudgetReferenceAccount = Contract.BudgetReferenceAccount
export type KeyReferenceWindow = Contract.KeyReferenceWindow
export type KeyAlignmentPreview = Contract.PreviewKeyAlignmentResponse

export function getKeyStatistics(params: Contract.GetKeyStatisticsQuery, options: RequestOptions) {
  return request<KeyStatistics>({
    ...adminRoutes.get_key_statistics,
    params,
    ...options,
  })
}

export function getKeyModelTotals(params: Contract.GetKeyModelTotalsQuery, options: RequestOptions) {
  return request<Contract.GetKeyModelTotalsResponse>({
    ...adminRoutes.get_key_model_totals,
    params,
    ...options,
  })
}

export function getBudgetReferenceAccounts(params: Contract.ListKeyBudgetReferenceAccountsQuery, options: RequestOptions) {
  return request<Contract.ListKeyBudgetReferenceAccountsResponse>({
    ...adminRoutes.list_key_budget_reference_accounts,
    params,
    ...options,
  })
}

export function previewKeyAlignment(params: Contract.PreviewKeyAlignmentQuery, options: RequestOptions) {
  return request<KeyAlignmentPreview>({
    ...adminRoutes.preview_key_alignment,
    params,
    ...options,
  })
}

export function alignKeyBudget(data: Contract.AlignKeyBudgetBody) {
  return request<Contract.AlignKeyBudgetResponse>({
    ...adminRoutes.align_key_budget,
    data,
  })
}
