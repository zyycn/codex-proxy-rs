import type { MaybeRefOrGetter } from 'vue'
import { useDocumentVisibility } from '@vueuse/core'
import { shallowRef, toValue, watch } from 'vue'

export const festivalModes = ['auto', 'off', 'christmas', 'spring'] as const
export type FestivalMode = typeof festivalModes[number]
export type Festival = Exclude<FestivalMode, 'off' | 'auto'>

const dayMs = 24 * 60 * 60 * 1000
const beijingOffsetMs = 8 * 60 * 60 * 1000

// 正月初一在公历当年的第几天（1 月 1 日为 1）。使用历表避免不同浏览器的农历换算相差一天。
// https://www.hko.gov.hk/tc/gts/time/conversion1_text.htm
const springFestivalDays = [
  [24, 43, 32, 22, 40, 29, 49, 38, 26, 45], // 2001–2010
  [34, 23, 41, 31, 50, 39, 28, 47, 36, 25], // 2011–2020
  [43, 32, 22, 41, 29, 48, 37, 26, 44, 34], // 2021–2030
  [23, 42, 31, 50, 39, 28, 46, 35, 24, 43], // 2031–2040
  [32, 22, 41, 30, 48, 37, 26, 45, 33, 23], // 2041–2050
  [42, 32, 50, 39, 28, 46, 35, 24, 43, 33], // 2051–2060
  [21, 40, 29, 48, 36, 26, 45, 34, 23, 42], // 2061–2070
  [31, 50, 38, 27, 46, 36, 24, 43, 33, 22], // 2071–2080
  [40, 29, 48, 37, 26, 45, 34, 24, 41, 30], // 2081–2090
  [49, 38, 27, 46, 36, 25, 43, 32, 21, 40], // 2091–2100
].flat()

export function festivalOn(date: Date): Festival | undefined {
  if (date.getMonth() === 11 && date.getDate() >= 20 && date.getDate() <= 26)
    return 'christmas'

  // 按北京时间的自然日计算，除夕固定为初一前一天，兼顾腊月廿九和三十。
  const beijing = date.getTime() + beijingOffsetMs
  const year = new Date(beijing).getUTCFullYear()
  const firstDay = springFestivalDays[year - 2001]
  if (firstDay === undefined)
    return
  const day = Math.floor((beijing - Date.UTC(year, 0, 1)) / dayMs) + 1
  if (day >= firstDay - 1 && day <= firstDay + 6)
    return 'spring'
}

export function useFestival(mode: MaybeRefOrGetter<FestivalMode>) {
  const active = shallowRef<Festival>()
  const visibility = useDocumentVisibility()
  watch([
    () => toValue(mode),
    visibility,
  ], ([value, state], _, onCleanup) => {
    if (value !== 'auto') {
      active.value = value === 'off'
        ? undefined
        : value
      return
    }
    let timer: number
    function refresh() {
      const today = new Date()
      active.value = festivalOn(today)
      const localMidnight = new Date(today.getFullYear(), today.getMonth(), today.getDate() + 1)
      const untilBeijingMidnight = dayMs - (today.getTime() + beijingOffsetMs) % dayMs
      timer = window.setTimeout(refresh, Math.min(localMidnight.getTime() - today.getTime(), untilBeijingMidnight))
    }
    if (state === 'visible') {
      refresh()
      onCleanup(() => window.clearTimeout(timer))
    }
  }, { immediate: true })
  return active
}
