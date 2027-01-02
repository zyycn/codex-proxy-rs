import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request, { requestOnce } from '../../request'

export const MAX_ACCOUNT_EXPORT = 200
export const MAX_ACCOUNT_IMPORT_ITEMS = 200
export const MAX_ACCOUNT_IMPORT_BYTES = 4 * 1024 * 1024

export type AccountImportResponse = Contract.ImportAccountsResponse
export type AccountImportParam = Contract.ImportAccountsBody
export type AccountImportSettings = Contract.AccountImportSettingsRequest
export type AccountImportTask = Contract.CreateAccountImportTaskResponse
export type AccountImportTaskDetail = Contract.GetAccountImportTaskResponse
export type AccountImportTaskItem = AccountImportTaskDetail['items'][number]
export type ImportItemStatus = AccountImportTaskItem['status']
export type AccountOAuthStartResponse = Contract.StartAccountAuthorizationResponse
export type AccountOAuthCompleteResponse = Contract.CompleteAccountAuthorizationResponse

export function exportAccounts(data: Contract.ExportAccountsQuery) {
  return requestOnce<Contract.ExportAccountsResponse>({
    ...adminRoutes.export_accounts,
    params: data,
  })
}

export function refreshAccount(data: Contract.RefreshAccountBody) {
  return request<Contract.RefreshAccountResponse>({
    ...adminRoutes.refresh_account,
    data,
  })
}

export function importAccounts(data: AccountImportParam, options: RequestOptions = {}) {
  return requestOnce<AccountImportResponse>({
    ...adminRoutes.import_accounts,
    ...providerInputBody(data),
    ...options,
  })
}

export function createAccountImportTask(data: Contract.CreateAccountImportTaskBody) {
  return requestOnce<AccountImportTask>({
    ...adminRoutes.create_account_import_task,
    ...providerInputBody(data),
  })
}

export function getAccountImportTasks(options: RequestOptions = {}) {
  return request<Contract.ListAccountImportTasksResponse>({
    ...adminRoutes.list_account_import_tasks,
    ...options,
  })
}

export function getAccountImportTask(data: Contract.GetAccountImportTaskQuery, options: RequestOptions = {}) {
  return request<AccountImportTaskDetail>({
    ...adminRoutes.get_account_import_task,
    params: data,
    ...options,
  })
}

export function stopAccountImportTask(data: Contract.StopAccountImportTaskBody) {
  return request<Contract.StopAccountImportTaskResponse>({
    ...adminRoutes.stop_account_import_task,
    data,
  })
}

export function startAccountOAuth(data: Contract.StartAccountAuthorizationBody, options: RequestOptions = {}) {
  return request<AccountOAuthStartResponse>({
    ...adminRoutes.start_account_authorization,
    ...providerInputBody(data),
    ...options,
  })
}

function providerInputBody(data: object) {
  // Provider 文档是不透明 JSON，先编码，避免 HTTP 客户端合并配置时过滤特殊字段名。
  return {
    headers: { 'Content-Type': 'application/json' },
    data: JSON.stringify(data),
  }
}

export function completeAccountOAuth(data: Contract.CompleteAccountAuthorizationBody, options: RequestOptions = {}) {
  return request<AccountOAuthCompleteResponse>({
    ...adminRoutes.complete_account_authorization,
    data,
    ...options,
  })
}
