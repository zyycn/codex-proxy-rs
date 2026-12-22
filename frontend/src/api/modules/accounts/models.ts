import type { RequestOptions } from '../../request'
import type { AccountIdParam, DaybreakTier } from './types'
import request from '../../request'

export interface AccountModelsResponse {
  models: Array<{ id: string, label: string, daybreak?: DaybreakTier[] }>
  observedAt?: string | null
  observedAtDisplay?: string
}

export interface AccountModelCatalogResponse {
  modelCount: number
  observedAt: string
  /** Codex `model_catalog_json` 的文件正文，原样落盘即可被客户端加载。 */
  catalog: unknown
}

export function getAccountModels(data: AccountIdParam, options: RequestOptions = {}) {
  return request<AccountModelsResponse>({
    url: '/api/admin/accounts/models',
    method: 'GET',
    params: data,
    ...options,
  })
}

export function getAccountModelCatalog(data: AccountIdParam, options: RequestOptions = {}) {
  return request<AccountModelCatalogResponse>({
    url: '/api/admin/accounts/models/catalog',
    method: 'GET',
    params: data,
    ...options,
  })
}

export function refreshAccountModels({ accountId, provider }: AccountIdParam & { provider?: string }, options: RequestOptions = {}) {
  return request<AccountModelsResponse>({
    url: '/api/admin/accounts/models/refresh',
    method: 'POST',
    data: { accountId },
    // OpenAI 由上游正文进度决定超时，弹窗通过 signal 取消等待
    timeout: provider === 'openai'
      ? 0
      : undefined,
    ...options,
  })
}
