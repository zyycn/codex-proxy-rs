import type { AccountDailyShift, AccountSchedulePolicy, ScheduleAccount, ScheduleGroup, ScheduleItem, SchedulePageQuery } from '@/api'

export type { AccountSchedulePolicy } from '@/api'

export interface Shift extends AccountDailyShift { account: string }
export interface Account {
  id: string
  name: string
  group: string
  color: 'blue' | 'cyan' | 'purple'
  groupIds: string[]
  subscription?: Pick<ScheduleAccount, 'authenticationKind' | 'planType' | 'planTypeDisplay'>
  kind?: 'group'
}
export type SchedulePageLoader = (query: SchedulePageQuery, signal?: AbortSignal) => Promise<{ items: Account[], total: number }>

export function decodeGroups(groups: ScheduleGroup[]) {
  const directory = new Map<string, Account>()
  const colors = ['blue', 'cyan', 'purple'] as const
  groups.forEach(({ id, name }, index) => {
    directory.set(id, {
      id: `group:${id}`,
      name,
      group: name,
      groupIds: [],
      kind: 'group',
      color: colors[index % colors.length]!,
    })
  })
  return directory
}

export function decodeTarget(row: ScheduleItem, groups: ReadonlyMap<string, Account>): Account {
  if (row.kind === 'group')
    return groups.get(row.id)!
  const primary = groups.get(row.groupIds[0] ?? '')
  return {
    id: `account:${row.id}`,
    name: row.name,
    group: primary?.name ?? '',
    groupIds: row.groupIds.map(id => `group:${id}`),
    color: primary?.color ?? 'blue',
    subscription: { planType: row.planType, planTypeDisplay: row.planTypeDisplay, authenticationKind: row.authenticationKind },
  }
}

export interface Roster {
  policy: AccountSchedulePolicy
  // 键存在即已加入排班；空数组表示该对象尚未设置班次
  shifts: ReadonlyMap<string, Shift[]>
}
