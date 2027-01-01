import type { UsageRecordDetail } from '@/api'
import { t } from '@/i18n'

// 详情弹窗共享的字段展示约定：占位符、标签/值样式，供弹窗与其子组件复用。
export const fieldLabelClass = 'text-z-xs leading-none font-bold text-z-text-quaternary'
export const fieldValueBaseClass
  = 'mt-1.5 mb-0 min-w-0 truncate text-z-sm leading-none font-bold text-z-text'

export function displayValue(value: unknown) {
  if (value === undefined || value === null || value === '')
    return '—'
  return String(value)
}

export function fieldValueClass(mono?: boolean) {
  return [
    fieldValueBaseClass,
    mono ? 'font-mono tabular-nums' : undefined,
  ]
}

export function isErrorUsageRecord(record: Pick<UsageRecordDetail, 'logicalOutcome'> | null) {
  return record?.logicalOutcome === 'failed' || record?.logicalOutcome === 'incomplete'
}

export function attemptOutcomeText(outcome: string) {
  const labels: Record<string, string> = {
    succeeded: t('common.status.success'),
    failed: t('common.status.failed'),
    cancelled: t('usage.status.cancelled'),
    incomplete: t('usage.health.notCompleted'),
    running: t('usage.request.inProgress'),
  }
  return labels[outcome] ?? outcome
}

export function attemptOutcomeClass(outcome: string) {
  if (outcome === 'succeeded')
    return 'text-z-success-text'
  if (outcome === 'failed')
    return 'text-z-error-text'
  if (outcome === 'incomplete')
    return 'text-z-warning-text'
  return 'text-z-text-secondary'
}
