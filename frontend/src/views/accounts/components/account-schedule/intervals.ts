import type { Shift } from './model'
import { t } from '@/i18n'

export const DAY = 1440
export interface Span { start: number, end: number }
export interface Occurrence extends Span { rule: Shift }

export function duration(rule: Span) {
  return rule.end > rule.start
    ? rule.end - rule.start
    : DAY - rule.start + rule.end
}
export function intervalLabel(rule: Span) {
  if (duration(rule) === DAY)
    return t('accounts.schedule.allDay')
  return `${hm(rule.start)} – ${rule.end < rule.start
    ? `${t('accounts.schedule.nextDay')} `
    : ''}${hm(rule.end)}`
}
export function mod(value: number, base: number) {
  return (value % base + base) % base
}
export function hm(time: number) {
  const m = mod(time, DAY)
  return `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`
}
export function parseTime(value: string) {
  const [h, m] = value.split(':').map(Number)
  return h * 60 + m
}
export function occurrences(rules: Shift[], view: Span): Occurrence[] {
  const found: Occurrence[] = []
  for (const rule of rules) {
    for (let offset = Math.floor(view.start / DAY) - 1; offset <= Math.floor(view.end / DAY); offset++) {
      const start = offset * DAY + rule.start
      const end = start + duration(rule)
      if (start < view.end && end > view.start)
        found.push({ rule, start, end })
    }
  }
  return found.sort((a, b) => a.start - b.start)
}
export function coverage(items: Occurrence[], view: Span) {
  const events = items.flatMap(({ start, end, rule }) => [
    {
      at: Math.max(view.start, start),
      id: rule.account,
      delta: 1,
    },
    {
      at: Math.min(view.end, end),
      id: rule.account,
      delta: -1,
    },
  ]).sort((a, b) => a.at - b.at)
  const active = new Map<string, number>()
  const segments: (Span & { count: number })[] = []
  let cursor = view.start
  function append(end: number) {
    if (end <= cursor)
      return
    const last = segments.at(-1)
    if (last?.count === active.size)
      last.end = end
    else segments.push({ start: cursor, end, count: active.size })
    cursor = end
  }
  for (const event of events) {
    append(event.at)
    const count = (active.get(event.id) ?? 0) + event.delta
    if (count)
      active.set(event.id, count)
    else active.delete(event.id)
  }
  append(view.end)
  return segments
}
export interface ShiftConflict {
  original: Shift
  remaining: Span[]
}

export function findShiftConflicts(item: Shift, rules: readonly Shift[]): ShiftConflict[] {
  const changes: ShiftConflict[] = []
  for (const original of rules) {
    if (item.id === original.id)
      continue
    const start = original.start
    const end = start + duration(original)
    const overlaps = occurrences([item], { start, end })
    if (!overlaps.length)
      continue

    const kept: Span[] = []
    let cursor = start
    for (const overlap of overlaps) {
      if (cursor < overlap.start)
        kept.push({ start: cursor, end: overlap.start })
      cursor = Math.max(cursor, overlap.end)
    }
    if (cursor < end)
      kept.push({ start: cursor, end })
    // 全天班被截去中段后，午夜两侧仍是同一个连续的跨夜班次
    if (end - start === DAY && kept.length === 2 && kept[0]!.start === start && kept[1]!.end === end) {
      kept.splice(0, 2, { start: kept[1]!.start, end: kept[0]!.end + DAY })
    }
    changes.push({
      original,
      remaining: kept.map(span => ({
        start: mod(span.start, DAY),
        end: mod(span.end, DAY),
      })),
    })
  }
  return changes
}
