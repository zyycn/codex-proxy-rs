import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type AccountModelsResponse = Contract.AccountModelsResponse
export type AccountModelCatalogResponse = Contract.AccountModelCatalogResponse

export function getAccountModels(params: Contract.AccountModelsQuery, options: RequestOptions = {}) {
  return request<AccountModelsResponse>({
    ...adminRoutes.account_models,
    params,
    ...options,
  })
}

export function getAccountModelCatalog(params: Contract.AccountModelCatalogQuery, options: RequestOptions = {}) {
  return request<AccountModelCatalogResponse>({
    ...adminRoutes.account_model_catalog,
    params,
    ...options,
  })
}

export function refreshAccountModels(data: Contract.RefreshAccountModelsBody, options: RequestOptions = {}) {
  return request<Contract.RefreshAccountModelsResponse>({
    ...adminRoutes.refresh_account_models,
    data,
    ...options,
  })
}
