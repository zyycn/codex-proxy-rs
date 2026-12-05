import type { Ref } from 'vue'
import type { Span } from './intervals'
import type { Shift } from './model'
import type { ScheduleSummary } from '@/api'
import { computed } from 'vue'
import { DAY, occurrences } from './intervals'

// 每个集合中的账号共享相同的排班来源；先合并其时段，再按人数计入时间轴
export function projectScheduleSummary(summary: ScheduleSummary, minute: number, shifts: ReadonlyMap<string, Shift[]>): ScheduleSummary {
  const { editing } = summary
  const edges = new Map<number, number>()
  function addSpan(start: number, end: number, count: number) {
    edges.set(start, (edges.get(start) ?? 0) + count)
    edges.set(end, (edges.get(end) ?? 0) - count)
  }
  for (const band of editing.bands)
    addSpan(band.start, band.end, band.count)
  let { available, offDuty } = editing
  const day = { start: 0, end: DAY }
  for (const cohort of editing.cohorts) {
    const spans: Span[] = cohort.fixed.map(([start, end]) => ({ start, end }))
    for (const target of cohort.targets)
      spans.push(...occurrences(shifts.get(target) ?? [], day))
    let coveredUntil = 0
    let onDuty = false
    for (const span of spans.sort((a, b) => a.start - b.start)) {
      const start = Math.max(coveredUntil, span.start, 0)
      const end = Math.min(span.end, DAY)
      if (start >= end)
        continue
      addSpan(start, end, cohort.count)
      onDuty ||= start <= minute && minute < end
      coveredUntil = end
    }
    if (onDuty)
      available += cohort.count
    else if (offDuty === null || cohort.example < offDuty)
      offDuty = cohort.example
  }
  const bands: ScheduleSummary['bands'] = []
  let count = 0
  let start = 0
  for (const [at, delta] of [...edges].sort(([a], [b]) => a - b)) {
    if (!delta && at !== DAY)
      continue
    if (at > start)
      bands.push({ start, end: at, count })
    count += delta
    start = at
  }
  const current = bands.find(b => b.start <= minute && minute < b.end)?.count ?? 0
  return {
    ...summary,
    available,
    offDuty,
    bands,
    current,
  }
}

export function useScheduleCoverage(summary: Readonly<Ref<ScheduleSummary | undefined>>, view: Readonly<Ref<Span>>, total: Readonly<Ref<number>>) {
  const bands = computed(() => {
    const clipped: ScheduleSummary['bands'] = []
    for (const offset of [0, DAY]) {
      for (const band of summary.value?.bands ?? []) {
        const start = Math.max(view.value.start, band.start + offset)
        const end = Math.min(view.value.end, band.end + offset)
        if (start >= end)
          continue
        const last = clipped.at(-1)
        if (last?.count === band.count)
          last.end = end
        else clipped.push({ start, end, count: band.count })
      }
    }
    return clipped
  })
  const gaps = computed(() => total.value
    ? bands.value.filter(b => b.count === 0)
    : [])
  return {
    bands,
    gaps,
    peak: computed(() => Math.max(0, ...bands.value.map(b => b.count))),
    gapDuration: computed(() => gaps.value.reduce((sum, gap) => sum + gap.end - gap.start, 0)),
  }
}
