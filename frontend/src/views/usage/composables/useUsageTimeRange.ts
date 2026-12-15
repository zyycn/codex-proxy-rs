import type { DatePickerValue } from '@codex-proxy/ui'
import { computed, shallowRef } from 'vue'

const maxRangeMs = 366 * 24 * 60 * 60 * 1000

export interface UsageTimeRangeParams {
  startTime: string
  endTime: string
}

function dateStart(date: Date, offset = 0) {
  return new Date(date.getFullYear(), date.getMonth(), date.getDate() + offset)
}

export function useUsageTimeRange() {
  const now = new Date()
  const pendingDate = shallowRef<Date | null>(null)
  const selectedDates = shallowRef<[Date, Date]>([
    dateStart(now),
    dateStart(now),
  ])
  const timeRange = computed<DatePickerValue>({
    get: () => selectedDates.value,
    set: (value) => {
      if (!Array.isArray(value) || value.length !== 2)
        return
      const [start, end] = value
      if (start instanceof Date && end instanceof Date && canSelectRange(start, end))
        selectedDates.value = [start, end]
    },
  })
  const rangeEnd = shallowRef(now.getTime())
  const timeRangeParams = computed(() => rangeParams(rangeEnd.value))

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

  function rangeParams(asOf: number): UsageTimeRangeParams {
    const [start, end] = selectedDates.value
    // 按日历推进到结束日期的次日零点，避免夏令时切换时漏计或多计一小时
    return {
      startTime: dateStart(start).toISOString(),
      endTime: new Date(Math.min(dateStart(end, 1).getTime(), asOf)).toISOString(),
    }
  }

  function refreshTimeRangeEnd() {
    rangeEnd.value = Date.now()
  }

  function latestTimeRangeParams() {
    return rangeParams(Date.now())
  }

  return {
    timeRange,
    timeRangeParams,
    disabledDate,
    handleCalendarChange,
    handlePickerVisibility,
    refreshTimeRangeEnd,
    latestTimeRangeParams,
  }
}
