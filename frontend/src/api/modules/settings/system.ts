import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { API_BASE_URL } from '../../constants'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type SystemUpdateChannel = Contract.SystemUpdateChannel
export type SystemUpdatePolicy = Contract.SystemUpdatePolicy
export type SystemVersion = Contract.SystemVersionResponse & { updateChannel: SystemUpdateChannel | 'unknown' }
export type SystemUpdateDetail = Contract.SystemUpdateDetailResponse
export type SystemUpdateAccepted = Contract.PerformSystemUpdateResponse
export type SystemUpdateEvent = Contract.SystemUpdateEventsResponse['data']
export type SystemUpdateStatus = Contract.SystemUpdateStatusResponse
export type SystemRestartPlan = Contract.SystemRestartPlanResponse
export type SystemRestartAccepted = Contract.SystemRestartResponse

export const systemUpdateEvents = {
  url: `${API_BASE_URL}${adminRoutes.system_update_events.url}`,
  event: 'update' satisfies Contract.SystemUpdateEventsResponse['event'],
} as const

export function getSystemVersion(options: RequestOptions = {}) {
  return request<SystemVersion>({
    ...adminRoutes.system_version,
    ...options,
  })
}

export function getSystemUpdateDetail(data: Contract.SystemUpdateDetailQuery, options: RequestOptions = {}) {
  return request<SystemUpdateDetail>({
    ...adminRoutes.system_update_detail,
    params: data,
    ...options,
  })
}

type SystemUpdateTarget = NonNullable<Contract.PerformSystemUpdateBody> & { channel: SystemUpdateChannel }

export function performSystemUpdate(data: SystemUpdateTarget, options: RequestOptions = {}) {
  return request<SystemUpdateAccepted>({
    ...adminRoutes.perform_system_update,
    data,
    ...options,
  })
}

export function checkSystemRestart(options: RequestOptions = {}) {
  return request<SystemRestartPlan>({
    ...adminRoutes.system_restart_plan,
    ...options,
  })
}

export function restartSystem(data: NonNullable<Contract.SystemRestartBody> = {}, options: RequestOptions = {}) {
  return request<SystemRestartAccepted>({
    ...adminRoutes.system_restart,
    data,
    ...options,
  })
}

export function getSystemUpdateStatus(options: RequestOptions = {}) {
  return request<SystemUpdateStatus>({
    ...adminRoutes.system_update_status,
    ...options,
  })
}
