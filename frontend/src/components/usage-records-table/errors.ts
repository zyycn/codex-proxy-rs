import type { UsageErrorFacts, UsageListRecord, UsageRecord } from '@/api'
import { t } from '@/i18n'

export type UsageErrorRecord = UsageErrorFacts & {
  provider: string | null
  logicalOutcome: string
}

export function usageDisplayOutcome(outcome: string, errorCode: string | null, errorKind: string | null): string {
  // 已开始交付的请求仍可能明确失败，展示不改变原始终态
  // 进程中断和缺少明确错误的断流保留未完成，不从 HTTP 状态或文案推断
  if (outcome === 'incomplete' && errorKind !== 'process_interrupted' && (errorCode || errorKind === 'timeout'))
    return 'failed'
  return outcome
}

export function usageErrorTitle(record: Pick<UsageErrorRecord, 'logicalOutcome' | 'errorCode' | 'errorKind'>): string {
  return usageDisplayOutcome(record.logicalOutcome, record.errorCode, record.errorKind) === 'incomplete'
    ? t('usage.error.responseIsNotComplete')
    : t('usage.error.requestFailed')
}

export function usageErrorOrigin(record: Pick<UsageErrorFacts, 'errorOrigin'>) {
  const origins = {
    proxy: {
      label: t('usage.error.origin.proxy'),
      className: 'text-z-blue-text',
      hint: null,
    },
    upstream: {
      label: t('usage.error.origin.upstream'),
      className: 'text-z-error-text',
      hint: null,
    },
    connection: {
      label: t('usage.error.origin.connection'),
      className: 'text-z-warning-text',
      hint: t('usage.error.origin.connectionHint'),
    },
    unknown: {
      label: t('usage.error.origin.unknown'),
      className: 'text-z-text-secondary',
      hint: t('usage.error.origin.unknownHint'),
    },
  }
  return { kind: record.errorOrigin, ...origins[record.errorOrigin] }
}

export function usageSendStateText(state: string) {
  switch (state) {
    case 'not_sent': return t('usage.error.sendState.notSent')
    case 'sent': return t('usage.error.sendState.sent')
    case 'ambiguous': return t('usage.error.sendState.ambiguous')
    case 'unknown': return t('usage.error.responseNotRecorded')
    default: return state
  }
}

function gatewayErrorMessage(kind: string | null, message: string | null) {
  if (kind === 'process_interrupted') {
    if (message === 'request did not reach a terminal state')
      return t('usage.error.processInterrupted')
    if (message === 'request recovery lease is missing')
      return t('usage.error.requestTrackingLost')
  }
  return message
}

export function usageErrorMessage(
  record: Pick<UsageRecord, 'errorKind' | 'logicalOutcome'>,
  message: string | null,
  upstreamMessage: string | null | undefined,
) {
  if (upstreamMessage)
    return upstreamMessage
  const saved = message?.trim()
  return saved && saved !== record.logicalOutcome
    ? gatewayErrorMessage(record.errorKind, saved.replace(/^OpenAI upstream failure: /, ''))
    : t('usage.error.noDetails')
}

export function usageErrorSummary(record: UsageListRecord) {
  if (record.errorOrigin === 'upstream' && record.errorCode?.trim().toLowerCase() === 'cyber_policy') {
    return {
      code: record.errorCode,
      text: t('usage.error.cyberPolicy'),
    }
  }

  return {
    code: record.errorKind || record.errorCode,
    text: usageErrorText(record),
  }
}

function usageErrorText(record: UsageListRecord): string {
  const reason = usageErrorReason(record.errorKind) || usageErrorReason(record.errorCode)
  if (reason)
    return reason

  // 历史限流分类也包含额度耗尽，只有记录了具体原因才能进一步区分
  if (record.errorKind === 'rate_limited' || record.errorCode === 'rate_limited')
    return t('usage.error.requestLimited')

  const upstreamClosed = record.websocketCloseCode != null
    || record.upstreamConnectionExitReason === 'upstream_close'
    || record.upstreamConnectionExitReason === 'normal_close'
  if (record.errorKind === 'upstream_unavailable' && upstreamClosed)
    return t('usage.error.upstreamConnectionClosed')

  return gatewayErrorMessage(record.errorKind, record.errorMessage) || record.errorCode || record.errorKind
    || (record.websocketCloseCode != null
      ? `WS ${record.websocketCloseCode}`
      : t('usage.error.noDetails'))
}

function usageErrorReason(code: string | null): string | undefined {
  switch (code) {
    case 'no_available_provider': return t('usage.error.noAvailableProvider')
    case 'account_pool_quota_exhausted':
    case 'quota_exhausted': return t('accounts.fields.quotaExhausted')
    case 'upstream_capacity_unavailable': return t('usage.error.upstreamCapacityUnavailable')
    case 'rate_limit_exceeded': return t('errors.common.rate-limited')
    case 'invalid_request': return t('errors.common.invalid-request')
    case 'upstream_connection_closed': return t('usage.error.upstreamConnectionClosed')
    case 'upstream_timeout': return t('common.errors.upstreamTimeout')
    case 'timeout':
    case 'request_timeout': return t('common.errors.timeout')
    case 'concurrency_queue_timeout': return t('usage.error.queueTimeout')
    case 'concurrency_queue_full': return t('usage.error.queueFull')
    case 'message_too_big': return t('errors.common.payload-too-large')
    case 'cancelled':
    case 'request_cancelled': return t('common.errors.canceled')
    case 'internal_error': return t('errors.common.internal')
  }
}
