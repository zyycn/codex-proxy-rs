import type { RequestOptions } from '../request'
import type { ProviderRequestProfile, ProviderRequestProfiles, ProviderRequestProfileUpdates } from '../types/request-profile'
import type { AccountGroupRef } from './groups'
import request, { requestBatch, requestOnce } from '../request'

export const MAX_API_KEY_BATCH_SIZE = 1000

export type ApiKeyRoutingScope = 'all' | 'groups'
export type ApiKeyBudgetPeriod = 'daily' | 'weekly' | 'all'

export interface ApiKeyPeerSharing {
  enabled: boolean
  sharePool: boolean
  shareQuota: boolean
  sharePlans: boolean
}

export interface ApiKeyValidity {
  startsAt: string | null
  expiresAt: string | null
}

export interface ApiKey extends ApiKeyBudget {
  validity: ApiKeyValidity
  validityStatus: 'scheduled' | 'active' | 'expired'
  startsAtDisplay: string | null
  expiresAtDisplay: string | null
  peerSharing: ApiKeyPeerSharing
  providerRequestProfileOverrides: ProviderRequestProfiles

  id: string
  name: string
  label: string | null
  prefix: string
  enabled: boolean
  maxConcurrency: number
  requestsPerMinute: number
  createdAt: string
  createdAtDisplay: string
  updatedAt: string
  updatedAtDisplay: string
  lastUsedAt: string | null
  lastUsedAtDisplay: string
  lastUsedAtFullDisplay: string | null
  routingScope: ApiKeyRoutingScope
  groups: AccountGroupRef[]
  providerKinds: string[]
}

export interface ApiKeyListResponse {
  items: ApiKey[]
  nextCursor: string | null
  total: number
}

export type ApiKeyOption = Pick<ApiKey, 'id' | 'name' | 'prefix' | 'enabled'>

export interface ApiKeyCreateResponse {
  id: string
  prefix: string
  plaintextKey: string
}

export interface ApiKeyRevealResponse {
  id: string
  plaintextKey: string
}

export interface ApiKeyMutationResponse {
  id: string
}

// 请求参数类型：仅定义 API 边界的形状，调用方不依赖显式声明。
interface ApiKeyListParams {
  cursor?: string
  limit: number
  search?: string
  sortBy?: string
  sortDirection?: string
}

export interface ApiKeyWriteParam {
  validity?: ApiKeyValidity
  peerSharing: ApiKeyPeerSharing
  name: string
  label: string | null
  groupIds: string[]
  maxConcurrency: number
  requestsPerMinute: number
  dailyLimitUsd: string
  weeklyLimitUsd: string
}

interface ApiKeyUpdateParam extends ApiKeyWriteParam {
  id: string
  providerRequestProfileOverrides: Record<string, ProviderRequestProfile | null>
}

interface ApiKeyCreateParam extends ApiKeyWriteParam {
  providerRequestProfileOverrides: ProviderRequestProfiles
  customKey?: string
}

interface ApiKeyIdParam {
  id: string
}

interface ApiKeyResetBudgetParam extends ApiKeyIdParam {
  period: ApiKeyBudgetPeriod
}

export function getApiKeys(params: ApiKeyListParams, options: RequestOptions = {}) {
  return request<ApiKeyListResponse>({
    url: '/api/admin/client-keys',
    method: 'GET',
    params,
    ...options,
  })
}

export function getApiKeyOptions(params: { groupId?: string, cursor?: string, limit?: number }, options: RequestOptions = {}) {
  return request<{ items: ApiKeyOption[], nextCursor: string | null }>({
    url: '/api/admin/client-keys/options',
    method: 'GET',
    params,
    ...options,
  })
}

export function createApiKey(data: ApiKeyCreateParam, options: RequestOptions = {}) {
  return request<ApiKeyCreateResponse>({
    url: '/api/admin/client-keys/create',
    method: 'POST',
    data,
    ...options,
  })
}

export interface ApiKeyBatchChanges extends Partial<Omit<ApiKeyWriteParam, 'name' | 'label' | 'peerSharing' | 'validity'>> {
  enabled?: boolean
  peerSharing?: Partial<ApiKeyPeerSharing>
  providerRequestProfileOverrides?: ProviderRequestProfileUpdates
  installationSeed?: string
}

export function batchUpdateApiKeys(data: ApiKeyBatchChanges & { ids: string[] }, options: RequestOptions = {}) {
  return requestOnce<{ updated: number, configRevision: number }>({
    url: '/api/admin/client-keys/batch-update',
    method: 'POST',
    data,
    ...options,
  })
}

export function updateApiKey(data: ApiKeyUpdateParam, options: RequestOptions = {}) {
  return request<ApiKeyMutationResponse>({
    url: '/api/admin/client-keys/update',
    method: 'POST',
    data,
    ...options,
  })
}

export function revealApiKey(params: ApiKeyIdParam, options: RequestOptions = {}) {
  return request<ApiKeyRevealResponse>({
    url: '/api/admin/client-keys/reveal',
    method: 'GET',
    params,
    ...options,
  })
}

export function deleteApiKeys(ids: string[], options: RequestOptions = {}) {
  return requestBatch<{ configRevision: number }>({
    url: '/api/admin/client-keys/delete',
    method: 'POST',
    data: ids,
    ...options,
  })
}

export function resetApiKeyBudget(data: ApiKeyResetBudgetParam) {
  return request<ApiKeyMutationResponse>({
    url: '/api/admin/client-keys/reset-budget',
    method: 'POST',
    data,
  })
}

export function disableApiKey(data: ApiKeyIdParam) {
  return request<ApiKeyMutationResponse>({
    url: '/api/admin/client-keys/disable',
    method: 'POST',
    data,
  })
}

export function enableApiKey(data: ApiKeyIdParam) {
  return request<ApiKeyMutationResponse>({
    url: '/api/admin/client-keys/enable',
    method: 'POST',
    data,
  })
}

export type KeyUsageMetric = 'costUsd' | 'tokens' | 'requests'
export type KeyStatisticsPeriod = '7d' | '30d'
export interface KeyUsageTotals {
  requests: number
  tokens: number | null
  costUsd: string | null
  hasMissingCost: boolean
  hasEstimatedCost: boolean
}
export interface KeyModelRow {
  model: string
  totals: KeyUsageTotals
  activeDays: number
  peakRequests: number
}
export interface ApiKeyBudget {
  dailyLimitUsd: string
  dailyUsedUsd: string
  dailyResetsAt: string | null
  dailyResetsAtDisplay: string | null
  weeklyLimitUsd: string
  weeklyUsedUsd: string
  weeklyResetsAt: string | null
  weeklyResetsAtDisplay: string | null
}
export interface KeyStatistics {
  budget: ApiKeyBudget
  dates: string[]
  asOf: number
  totals: KeyUsageTotals
  modelCount: number
  series: { model: string | null, points: { date: string, value: string | null }[] }[]
}
export function getKeyStatistics(params: { id: string, period: KeyStatisticsPeriod, metric: KeyUsageMetric, asOf?: number }, options: RequestOptions) {
  return request<KeyStatistics>({
    url: '/api/admin/client-keys/statistics',
    method: 'GET',
    params,
    ...options,
  })
}
export function getKeyModelTotals(params: { id: string, period: KeyStatisticsPeriod, asOf: number }, options: RequestOptions) {
  return request<KeyModelRow[]>({
    url: '/api/admin/client-keys/statistics/models',
    method: 'GET',
    params,
    ...options,
  })
}

export interface BudgetReferenceAccount {
  platformIcon?: string | null
  id: string
  name: string
  email: string | null
  provider: string
}

export function getBudgetReferenceAccounts(params: { id: string, search?: string, cursor?: string }, options: RequestOptions) {
  return request<{ items: BudgetReferenceAccount[], nextCursor: string | null }>({
    url: '/api/admin/client-keys/budget-reference-accounts',
    method: 'GET',
    params,
    ...options,
  })
}

export interface KeyReferenceWindow {
  key: string
  label: string
  period: 'daily' | 'weekly'
  startsAt: string
  startsAtDisplay: string
  endsAt: string
  endsAtDisplay: string
}

export interface KeyAlignmentPreview {
  revision: number
  windows: KeyReferenceWindow[]
}

export function previewKeyAlignment(params: { id: string, accountId: string }, options: RequestOptions) {
  return request<KeyAlignmentPreview>({
    url: '/api/admin/client-keys/budget-alignment',
    method: 'GET',
    params,
    ...options,
  })
}

export function alignKeyBudget(data: { id: string, accountId: string, revision: number, windowKey: string, startsAt: string, endsAt: string }) {
  return request<number>({ url: '/api/admin/client-keys/budget-alignment', method: 'POST', data })
}
