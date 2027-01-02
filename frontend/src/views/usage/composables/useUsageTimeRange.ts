import type { DatePickerValue } from '@codex-proxy/ui'
import { computed, shallowRef } from 'vue'

const maxRangeMs = 366 * 24 * 60 * 60 * 1000

export type UsageDateRange = [Date, Date]

function dateStart(date: Date, offset = 0) {
  return new Date(date.getFullYear(), date.getMonth(), date.getDate() + offset)
}

export function usageTimeRangeParams([start, end]: UsageDateRange, asOf: number) {
  // 默认和重新选中今天时，都由服务端按部署时区划分今日。
  const today = dateStart(new Date(asOf)).getTime()
  if (start.getTime() === today && end.getTime() === today)
    return { period: 'today' as const, asOf }

  // 按日历推进到结束日期的次日零点，避免夏令时切换时漏计或多计一小时
  const from = dateStart(start)
  const until = Math.min(dateStart(end, 1).getTime(), asOf)
  return {
    startTime: from.toISOString(),
    // 显式范围要求起点早于终点，恰好在本地零点选当天时保留首毫秒
    endTime: new Date(Math.max(from.getTime() + 1, until)).toISOString(),
  }
}

export function useUsageTimeRange() {
  const pendingDate = shallowRef<Date | null>(null)
  const now = new Date()
  const selectedDates = shallowRef<UsageDateRange>([
    dateStart(now),
    dateStart(now),
  ])
  const timeRange = computed<UsageDateRange, DatePickerValue>({
    get: () => selectedDates.value,
    set: (value) => {
      if (!Array.isArray(value) || value.length !== 2)
        return
      const [start, end] = value
      if (start instanceof Date && end instanceof Date && canSelectRange(start, end))
        selectedDates.value = [start, end]
    },
  })

  function handlePickerVisibility(visible: boolean) {
    if (!visible)
      pendingDate.value = null
  }

  function handleCalendarChange([start, end]: [Date | null, Date | null]) {
    pendingDate.value = end ? null : start
  }

  function canSelectRange(start: Date, end: Date) {
    const today = dateStart(new Date())
    if (start > end || end > today)
      return false
    // 接口按实际时长校验，预留完整结束日，避免当天稍后刷新时超限
    return dateStart(end, 1).getTime() - start.getTime() <= maxRangeMs
  }

  function disabledDate(date: Date) {
    const first = pendingDate.value ?? date
    return date < first
      ? !canSelectRange(date, first)
      : !canSelectRange(first, date)
  }

  return {
    timeRange,
    disabledDate,
    handleCalendarChange,
    handlePickerVisibility,
  }
}
