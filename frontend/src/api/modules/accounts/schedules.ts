import request from '../../request'

export interface AccountDailyShift {
  id: string
  start: number
  end: number
}

export interface AccountSchedulePolicy {
  enabled: boolean
  offShiftSession: 'rebind' | 'keep'
  earlyFinish: boolean
  limitPercent: number
}

export interface ScheduleAccount {
  id: string
  name: string
  groupIds: string[]
  authenticationKind: string
  planType: string | null
  planTypeDisplay: string | null
}

export interface ScheduleGroup { id: string, name: string }

export interface AccountScheduleTargetChange {
  kind: 'account' | 'group'
  id: string
  action: 'remove' | { set: AccountDailyShift[] }
}

export interface ScheduleSummary {
  targetCount: number
  poolCount: number
  available: number
  offDuty: string | null
  visible: number
  current: number
  bands: ScheduleBand[]
  editing: {
    bands: ScheduleBand[]
    available: number
    offDuty: string | null
    cohorts: { targets: string[], fixed: [number, number][], count: number, example: string }[]
  }
}

export interface ScheduleBand {
  start: number
  end: number
  count: number
}
export type ScheduleScope = 'roster' | 'account' | 'group'
export interface SchedulePageQuery {
  scope: ScheduleScope
  page: number
  pageSize: number
  search: string
  groupId?: string
  includeSummary?: boolean
}
export type ScheduleItem = (
  | ({ kind: 'account' } & ScheduleAccount)
  | ({ kind: 'group' } & ScheduleGroup)
) & { shifts: AccountDailyShift[] | null }

export function queryAccountSchedules(query: SchedulePageQuery & { revision?: number, targets: AccountScheduleTargetChange[], clear: boolean }, signal?: AbortSignal) {
  return request<{ revision: number, policy: AccountSchedulePolicy, groups?: ScheduleGroup[], summary?: ScheduleSummary, clock?: { validForMillis: number, unixMillis: number, minute: number }, items: ScheduleItem[], total: number }>({
    url: '/api/admin/accounts/schedules/query',
    method: 'POST',
    data: query,
    silent: true,
    signal,
  })
}

export function updateAccountSchedules(revision: number, targets: AccountScheduleTargetChange[], policy?: AccountSchedulePolicy, clear = false) {
  return request<number>({
    url: '/api/admin/accounts/schedules/update',
    method: 'POST',
    data: { revision, targets, policy, clear },
  })
}
