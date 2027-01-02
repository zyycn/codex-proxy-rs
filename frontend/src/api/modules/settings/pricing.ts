import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request, { requestOnce } from '../../request'

export type PriceBand = 'standard' | 'fast' | 'ultrafast' | 'flex' | 'long_standard' | 'long_fast' | 'long_ultrafast' | 'long_flex' | 'image'

export type TokenPrices = Contract.TokenPriceOverride
export type ModelPricing = Contract.ModelPriceOverride
export type PricingMap = Contract.PricingResponse['defaults']
export type PricingCatalog = Contract.PricingResponse & { supportedBands: Record<string, PriceBand[]> }
export type PricingChange = Contract.UpdatePricingBody['change']
export type PricingSyncPreview = Contract.PreviewPricingSyncResponse
export type PricingSyncRequest = Contract.SyncPricingBody

export function getPricing(options: RequestOptions = {}) {
  return request<PricingCatalog>({
    ...adminRoutes.pricing,
    ...options,
  })
}

export function updatePricing(data: Contract.UpdatePricingBody) {
  return requestOnce<void>({
    ...adminRoutes.update_pricing,
    data,
  })
}

export function previewPricingSync() {
  return request<PricingSyncPreview>({
    ...adminRoutes.preview_pricing_sync,
    timeout: 40_000,
  })
}

export function syncPricing(data: PricingSyncRequest) {
  return requestOnce<void>({
    ...adminRoutes.sync_pricing,
    data,
    timeout: 45_000,
  })
}
