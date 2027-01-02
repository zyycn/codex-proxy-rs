import type * as Contract from '../generated/admin'
import type { RequestOptions } from '../request'
import { adminRoutes } from '../generated/admin'
import request, { requestBatch } from '../request'

export const MAX_ACCOUNT_GROUP_BATCH_SIZE = 1000

export type FastMode = Contract.FastMode
export type AccountGroupRef = Contract.AccountGroupRefView
export type AccountGroup = Contract.AccountGroupView
export type AccountGroupPermissions = Pick<AccountGroup, Extract<keyof AccountGroup, `allow${string}`>>
export type AccountGroupAccountSummary = AccountGroup['accountSummary']
export type AccountGroupCapacity = AccountGroup['capacity']
export type AccountGroupUsage = AccountGroup['usage']
export type AccountGroupListResponse = Contract.ListAccountGroupsResponse
export type AccountGroupPageMeta = AccountGroupListResponse['page']
export type AccountGroupOptionsResponse = Contract.ListAccountGroupOptionsResponse
export type AccountGroupMutationResponse = Contract.AccountGroupMutationData

export function getAccountGroups(params: Contract.ListAccountGroupsQuery, options: RequestOptions = {}) {
  return request<AccountGroupListResponse>({
    ...adminRoutes.list_account_groups,
    params,
    ...options,
  })
}

export function getAccountGroupOptions(params: Contract.ListAccountGroupOptionsQuery, options: RequestOptions = {}) {
  return request<AccountGroupOptionsResponse>({
    ...adminRoutes.list_account_group_options,
    params,
    ...options,
  })
}

export function getAccountGroupModels(params: Contract.GetAccountGroupModelsQuery, options: RequestOptions = {}) {
  return request<Contract.GetAccountGroupModelsResponse>({
    ...adminRoutes.get_account_group_models,
    params,
    ...options,
  })
}

export function createAccountGroup(data: Contract.CreateAccountGroupBody) {
  return request<Contract.CreateAccountGroupResponse>({
    ...adminRoutes.create_account_group,
    data,
  })
}

export function updateAccountGroup(data: Contract.UpdateAccountGroupBody) {
  return request<Contract.UpdateAccountGroupResponse>({
    ...adminRoutes.update_account_group,
    data,
  })
}

export function enableAccountGroup(data: Contract.EnableAccountGroupBody) {
  return request<Contract.EnableAccountGroupResponse>({
    ...adminRoutes.enable_account_group,
    data,
  })
}

export function disableAccountGroup(data: Contract.DisableAccountGroupBody) {
  return request<Contract.DisableAccountGroupResponse>({
    ...adminRoutes.disable_account_group,
    data,
  })
}

export function deleteAccountGroups(ids: Contract.DeleteAccountGroupsBody, options: RequestOptions = {}) {
  return requestBatch<Contract.ConfigRevisionData>({
    ...adminRoutes.delete_account_groups,
    data: ids,
    ...options,
  })
}
