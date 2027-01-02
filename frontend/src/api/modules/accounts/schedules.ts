import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request, { requestOnce } from '../../request'

export type AccountDailyShift = Contract.DailyShift
export type AccountSchedulePolicy = Contract.SchedulePolicy
export type AccountScheduleTargetChange = Contract.TargetChange
export type ScheduleAccount = Contract.ScheduleAccount
export type ScheduleGroup = Contract.ScheduleGroup
export type ScheduleSummary = Contract.ScheduleSummary
export type ScheduleBand = Contract.ScheduleBand
export type ScheduleScope = Contract.ScheduleScope
export type ScheduleItem = Contract.ScheduleItem
export type SchedulePageQuery = Omit<Contract.QueryAccountSchedulesBody, 'revision' | 'targets' | 'clear'>

export function queryAccountSchedules(data: Contract.QueryAccountSchedulesBody, options: RequestOptions = {}) {
  return request<Contract.QueryAccountSchedulesResponse>({
    ...adminRoutes.query_account_schedules,
    data,
    ...options,
  })
}

export function updateAccountSchedules(data: Contract.UpdateAccountSchedulesBody) {
  return requestOnce<Contract.UpdateAccountSchedulesResponse>({
    ...adminRoutes.update_account_schedules,
    data,
  })
}
