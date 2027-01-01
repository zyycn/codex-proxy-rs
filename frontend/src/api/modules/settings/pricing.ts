import type { RequestOptions } from '../../request'
import request, { requestOnce } from '../../request'

export type PriceBand = 'standard' | 'fast' | 'ultrafast' | 'flex' | 'long_standard' | 'long_fast' | 'long_ultrafast' | 'long_flex' | 'image'

export interface TokenPrices {
  input: string
  output: string
  cacheRead: string
  cacheWrite: string
}

export interface ModelPricing {
  multiplierBps: number
  bands: Partial<Record<PriceBand, TokenPrices>>
}

export type PricingMap = Record<string, Record<string, ModelPricing>>

export interface PricingCatalog {
  supportedBands: Record<string, PriceBand[]>
  defaults: PricingMap
  synced: PricingMap
  overrides: PricingMap
  syncedAt: string | null
  syncedAtDisplay: string | null
}

export type PricingChange
  = | { action: 'replace', pricing: ModelPricing }
    | { action: 'multiplier', multiplierBps: number }
    | { action: 'reset' }
    | { action: 'delete' }

export interface PricingSyncPreview {
  prices: PricingMap
  skipped: string[]
}

export interface PricingSyncRequest {
  preview: PricingSyncPreview
  models: Record<string, string[]>
}

interface UpdatePricingParam {
  provider: string
  models: string[]
  change: PricingChange
}

interface PricingMutationResponse {
  saved: boolean
}

export function getPricing(options: RequestOptions = {}) {
  return request<PricingCatalog>({
    url: '/api/admin/settings/pricing',
    method: 'GET',
    ...options,
  })
}

export function updatePricing(data: UpdatePricingParam) {
  return requestOnce<PricingMutationResponse>({
    url: '/api/admin/settings/pricing/update',
    method: 'POST',
    data,
  })
}

export function previewPricingSync() {
  return request<PricingSyncPreview>({
    url: '/api/admin/settings/pricing/sync/preview',
    method: 'POST',
    timeout: 40_000,
  })
}

export function syncPricing(data: PricingSyncRequest) {
  return requestOnce<PricingMutationResponse>({
    url: '/api/admin/settings/pricing/sync',
    method: 'POST',
    data,
    timeout: 45_000,
  })
}
