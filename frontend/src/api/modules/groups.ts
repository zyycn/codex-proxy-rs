import type { RequestOptions } from '../request'
import type { BatchResult } from '../types/batch'
import type { AccountModelAccess } from './accounts'
import request, { requestOnce } from '../request'

export const MAX_ACCOUNT_GROUP_BATCH_SIZE = 1000

export type FastMode = 'default' | 'enabled' | 'disabled' | 'ultrafast'

export interface AccountGroupRef {
  id: string
  name: string
  color: string
  enabled: boolean
}

export interface AccountGroupAccountSummary {
  available: number
  limited: number
  total: number
}

export interface AccountGroupCapacity {
  usedSlots: number | null
  totalSlots: number | null
}

export interface AccountGroupUsage {
  todayUsd: string
  retainedTotalUsd: string
}

export interface AccountGroupPermissions {
  allowImageGeneration: boolean
  allowSubagents: boolean
  allowSound: boolean
  allowVideoUnderstanding: boolean
  allowLive: boolean
  allowTranscription: boolean
}

export interface AccountGroup extends AccountGroupRef, AccountGroupPermissions {
  fastMode: FastMode
  modelAccess: AccountModelAccess
  description: string | null
  memberCount: number
  providerCounts: Record<string, number>
  clientKeyCount: number
  accountSummary: AccountGroupAccountSummary
  capacity: AccountGroupCapacity
  usage: AccountGroupUsage
  createdAt: string
  createdAtDisplay: string
  updatedAt: string
  updatedAtDisplay: string
}

export interface AccountGroupPageMeta {
  page: number
  pageSize: number
  total: number
  totalPages: number
}

export interface AccountGroupListResponse {
  items: AccountGroup[]
  page: AccountGroupPageMeta
  configRevision: number
}

export interface AccountGroupOptionsResponse {
  items: AccountGroupRef[]
  page: AccountGroupPageMeta
  configRevision: number
}

export interface AccountGroupMutationResponse {
  id: string
  record: AccountGroup | null
  configRevision: number
}

interface AccountGroupListParams {
  page: number
  pageSize: number
  search?: string
  enabled?: boolean
}

interface AccountGroupCreateParam extends Partial<AccountGroupPermissions> {
  fastMode?: FastMode
  modelAccess?: AccountModelAccess
  name: string
  description: string | null
  color: string
}

interface AccountGroupUpdateParam extends AccountGroupCreateParam {
  id: string
}

interface AccountGroupIdParam {
  id: string
}

export function getAccountGroups(params: AccountGroupListParams, options: RequestOptions = {}) {
  return request<AccountGroupListResponse>({
    url: '/api/admin/account-groups',
    method: 'GET',
    params,
    ...options,
  })
}

export function getAccountGroupOptions(params: AccountGroupListParams, options: RequestOptions = {}) {
  return request<AccountGroupOptionsResponse>({
    url: '/api/admin/account-groups/options',
    method: 'GET',
    params,
    ...options,
  })
}

export function getAccountGroupModels(params: AccountGroupIdParam, options: RequestOptions = {}) {
  return request<{ models: Array<{ id: string, label: string }> }>({
    url: '/api/admin/account-groups/models',
    method: 'GET',
    params,
    ...options,
  })
}

export function createAccountGroup(data: AccountGroupCreateParam) {
  return request<AccountGroupMutationResponse>({
    url: '/api/admin/account-groups/create',
    method: 'POST',
    data,
  })
}

export function updateAccountGroup(data: AccountGroupUpdateParam) {
  return request<AccountGroupMutationResponse>({
    url: '/api/admin/account-groups/update',
    method: 'POST',
    data,
  })
}

export function enableAccountGroup(data: AccountGroupIdParam) {
  return request<AccountGroupMutationResponse>({
    url: '/api/admin/account-groups/enable',
    method: 'POST',
    data,
  })
}

export function disableAccountGroup(data: AccountGroupIdParam) {
  return request<AccountGroupMutationResponse>({
    url: '/api/admin/account-groups/disable',
    method: 'POST',
    data,
  })
}

export function deleteAccountGroups(ids: string[], options: RequestOptions = {}) {
  return requestOnce<BatchResult<{ configRevision: number }>[]>({
    url: '/api/admin/account-groups/delete',
    method: 'POST',
    data: ids,
    ...options,
  })
}
