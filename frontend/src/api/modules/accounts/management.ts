import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request, { requestBatch, requestOnce } from '../../request'

export const MAX_ACCOUNT_BATCH_UPDATE = 1000
export const MAX_ACCOUNT_BATCH_DELETE = 200

export type AccountPageMeta = Contract.PageMeta
export type AccountSummary = Contract.AccountSummaryView
export type AccountListResponse = Contract.ListAccountsResponse
export type AccountUpdateResponse = Contract.UpdateAccountResponse
export type AccountBatchUpdateResponse = Contract.BatchUpdateAccountsResponse
export type AccountConnectionUpdate = Contract.AccountConnectionUpdateRequest
export type AccountConcurrencyEntry = Contract.AccountConcurrencyEntry
export type AccountConcurrencyPage = Contract.AccountConcurrencyResponse

export function getAccounts(params: Contract.ListAccountsQuery, options: RequestOptions = {}) {
  return request<AccountListResponse>({
    ...adminRoutes.list_accounts,
    params,
    ...options,
  })
}

export function getAccountDetail(params: Contract.AccountDetailQuery, options: RequestOptions = {}) {
  return request<Contract.AccountDetailResponse>({
    ...adminRoutes.account_detail,
    params,
    ...options,
  })
}

export function recoverAccount(data: Contract.RecoverAccountBody) {
  return request<Contract.RecoverAccountResponse>({
    ...adminRoutes.recover_account,
    data,
  })
}

export function updateAccount(data: Contract.UpdateAccountBody) {
  return request<AccountUpdateResponse>({
    ...adminRoutes.update_account,
    data,
  })
}

export function batchUpdateAccounts(data: Contract.BatchUpdateAccountsBody) {
  return requestOnce<AccountBatchUpdateResponse>({
    ...adminRoutes.batch_update_accounts,
    data,
  })
}

export function deleteAccounts(data: Contract.DeleteAccountsBody, options: RequestOptions = {}) {
  return requestBatch<Contract.ConfigRevisionData>({
    ...adminRoutes.delete_accounts,
    data,
    ...options,
  }, data.length)
}

export function getAccountConcurrency(params: Contract.AccountConcurrencyQuery, options: RequestOptions = {}) {
  return request<AccountConcurrencyPage>({
    ...adminRoutes.account_concurrency,
    params,
    ...options,
  })
}
