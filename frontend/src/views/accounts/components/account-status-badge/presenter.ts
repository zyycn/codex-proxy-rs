import type { Component } from 'vue'
import type { AccountErrorReason, AccountProtectionRule, AccountQuota, AccountStatus } from '@/api'
import { AlertTriangle, CircleCheck, Gauge, Globe, Power, Timer } from '@lucide/vue'
import { computed } from 'vue'
import { quotaWindowLabel } from '@/components/account-usage-window/presenter'
import { t } from '@/i18n'

import { errorReasonLabels, groupedAccountQuotaWindows, statusLabels, statusTones } from '../../constants'

type AccountStatusTone = (typeof statusTones)[AccountStatus]

interface AccountStatusDetail {
  title?: string
  description: string
  recoveryHint: string
  icon: Component
}

interface AccountStatusStyle {
  text: string
  dot: string
  badge: string
  icon: string
}

interface AccountStatusPresentation {
  statusStyle: AccountStatusStyle
  label: string
  title: string
  description: string
  recoveryHint: string
  icon: Component
  hasDetail: boolean
  errorText: string | null
  times: { key: string, label: string, value: string }[]
  protectionRules: AccountProtectionRule[]
  limitedGroups: { key: string, label: string, untilDisplay: string }[]
  modelRateLimits: { model: string, remaining: string, untilDisplay: string }[]
  triggerLabel: string
}

interface AccountStatusPresentationInput {
  quota?: AccountQuota
  status: AccountStatus
  proxyPaused: boolean
  errorReason: AccountErrorReason | null
  errorMessage: string | null
  rateLimitRecoveryDisplay: AccountQuota['rateLimitRecoveryDisplay']
  rateLimitReason: 'upstream_rate_limit' | 'error_protection' | null
  protectionRules: AccountProtectionRule[]
  recoveryProbeRequired: boolean
  nextRefreshAt: string | null
  nextRefreshAtDisplay: string | null
  now: number
}

const statusStyles: Record<AccountStatusTone, AccountStatusStyle> = {
  success: {
    text: 'text-z-success-text',
    dot: 'bg-z-success',
    badge: 'bg-z-success-container text-z-success-on-container',
    icon: 'bg-z-success-container text-z-success-on-container',
  },
  danger: {
    text: 'text-z-error-text',
    dot: 'bg-z-error',
    badge: 'bg-z-error-container text-z-error-on-container',
    icon: 'bg-z-error-container text-z-error-on-container',
  },
  warning: {
    text: 'text-z-warning-text',
    dot: 'bg-z-warning',
    badge: 'bg-z-warning-container text-z-warning-on-container',
    icon: 'bg-z-warning-container text-z-warning-on-container',
  },
  info: {
    text: 'text-z-info-text',
    dot: 'bg-z-info',
    badge: 'bg-z-info-container text-z-info-on-container',
    icon: 'bg-z-info-container text-z-info-on-container',
  },
  normal: {
    text: 'text-z-text-secondary',
    dot: 'bg-z-text-quaternary',
    badge: 'bg-z-fill-quaternary text-z-text-secondary',
    icon: 'bg-z-fill-quaternary text-z-text-secondary',
  },
}

const details = computed<Record<AccountStatus | 'refresh_backoff' | 'group_limit', AccountStatusDetail>>(() => ({
  group_limit: {
    title: t('accounts.status.groupQuotaLimited'),
    description: t('accounts.status.groupLimitScope'),
    recoveryHint: t('accounts.status.groupLimitRecovery'),
    icon: Gauge,
  },
  quota_paused: {
    description: t('accounts.quotaSettings.reached', {
      windows: t('accounts.quota.general'),
    }),
    recoveryHint: t('accounts.quotaSettings.recovery'),
    icon: Gauge,
  },
  refresh_backoff: {
    title: t('accounts.status.oauthRefreshBackoff'),
    description: t('accounts.status.refreshFailedHelp'),
    recoveryHint: t('accounts.status.retryScheduledHelp'),
    icon: Timer,
  },
  normal: {
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: CircleCheck,
  },
  quota_exhausted: {
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: Gauge,
  },
  rate_limited: {
    description: t('accounts.status.rateLimitedHelp'),
    recoveryHint: t('accounts.status.cooldownHelp'),
    icon: Timer,
  },
  disabled: {
    description: t('accounts.status.attentionHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: Power,
  },
  error: {
    description: t('accounts.status.credentialsHelp'),
    recoveryHint: t('accounts.status.retestHelp'),
    icon: AlertTriangle,
  },
}))

const errorRecoveryHints = computed<Record<AccountErrorReason, string>>(() => ({
  account_unverified: t('accounts.status.reauthorizeHelp'),
  access_token_expired: t('accounts.status.reauthorizeHelp'),
  credential_expired: t('accounts.status.reauthorizeHelp'),
  credential_invalid: t('accounts.status.replaceCredentialsHelp'),
  account_banned: t('accounts.status.upstreamRestrictionHelp'),
}))

function recoveryText(recovery: NonNullable<AccountQuota['rateLimitRecoveryDisplay']>) {
  if (recovery.kind === 'waiting_for_probe')
    return t('accounts.status.waitingForProbe')
  if (recovery.kind === 'absolute')
    return recovery.value

  const { hours, minutes } = recovery
  if (!hours)
    return t('accounts.status.minutesRemaining', { count: minutes }, minutes)
  if (!minutes)
    return t('accounts.status.hoursRemaining', { count: hours }, hours)
  return t('accounts.status.hoursMinutesRemaining', { hours, minutes })
}

export function resolveAccountStatusPresentation(
  input: AccountStatusPresentationInput,
): AccountStatusPresentation {
  const { status, quota } = input
  // 同组多个窗口共享一条拒绝，状态列覆盖所有组，不依赖用量列当前展示的组
  const limitedGroups = groupedAccountQuotaWindows((quota?.windows ?? []).filter(window =>
    window.groupDeniedUntil && Date.parse(window.groupDeniedUntil) > input.now,
  )).map(({ key, label, windows }) => ({
    key,
    label: label ?? quotaWindowLabel(windows[0]!),
    untilDisplay: windows[0]!.groupDeniedUntilDisplay ?? '—',
  }))
  // 状态标签与筛选同源，代理限制只补充停用原因和恢复操作
  const label = statusLabels.value[status]
  const proxyPaused = status === 'disabled' && input.proxyPaused
  const isBackoff = status !== 'disabled'
    && input.nextRefreshAt !== null
    && Date.parse(input.nextRefreshAt) > input.now
  const modelRateLimits = (quota?.modelRateLimits ?? []).map((limit) => {
    const seconds = Math.max(0, Math.ceil((Date.parse(limit.until) - input.now) / 1000))
    return {
      model: limit.model,
      remaining: seconds > 0
        ? t('accounts.status.modelCooldownRemaining', { seconds })
        : t('accounts.status.modelCooldownEnded'),
      untilDisplay: seconds > 0
        ? limit.untilDisplay
        : '',
    }
  })
  const pausedWindows = status === 'quota_paused' && quota
    ? quota.pausedWindows.map((key) => {
        const window = quota.windows.find(w => w.key === key)
        return {
          key,
          label: window
            ? quotaWindowLabel(window)
            : key,
          reset: window?.resetAtDisplay,
        }
      })
    : []
  const isProtected = status === 'rate_limited' && input.rateLimitReason === 'error_protection'
  const waitsForProbe = isProtected && input.recoveryProbeRequired
  const groupLimit = status === 'rate_limited' && !input.rateLimitReason && !quota?.rateLimitedUntil && limitedGroups.length > 0
  const detail = groupLimit
    ? details.value.group_limit
    : status === 'normal' && isBackoff
      ? details.value.refresh_backoff
      : details.value[status]
  let { title = label, description, recoveryHint, icon } = detail
  if (proxyPaused) {
    icon = Globe
    description = t('accounts.status.proxyPauseHelp')
    recoveryHint = t('accounts.status.proxyRecovery')
  }
  else if (isProtected) {
    title = t('accounts.status.errorProtection')
    description = t('accounts.status.protectionFailuresHelp')
    recoveryHint = waitsForProbe
      ? t('accounts.status.recoveryProbeHelp')
      : t('accounts.status.recoveryHelp')
  }
  else if (status === 'quota_exhausted' && limitedGroups.length) {
    description = t('accounts.status.allGroupsExhausted')
    recoveryHint = t('accounts.status.groupLimitRecovery')
  }
  else if (!groupLimit && status === 'rate_limited' && modelRateLimits.length && !quota?.rateLimitedUntil) {
    description = t('accounts.status.modelLimitScope')
  }
  else if (status === 'error' && input.errorReason) {
    title = errorReasonLabels.value[input.errorReason]
    recoveryHint = isBackoff && input.errorReason === 'access_token_expired'
      ? t('accounts.status.retryScheduledHelp')
      : errorRecoveryHints.value[input.errorReason]
  }
  else if (pausedWindows.length) {
    description = t('accounts.quotaSettings.reached', {
      windows: pausedWindows.map(w => w.label).join(' / '),
    })
  }
  const nextRefreshDisplay = isBackoff ? input.nextRefreshAtDisplay : null
  const times: AccountStatusPresentation['times'] = []
  if (status === 'rate_limited' && input.rateLimitRecoveryDisplay) {
    times.push({
      key: 'cooldown',
      label: waitsForProbe
        ? t('accounts.status.resumeDetection')
        : t('accounts.status.expectedToRecover'),
      value: recoveryText(input.rateLimitRecoveryDisplay),
    })
  }
  for (const window of pausedWindows) {
    if (window.reset && window.reset !== '—') {
      times.push({
        key: window.key,
        label: pausedWindows.length === 1
          ? t('accounts.quotaSettings.expectedReset')
          : t('accounts.quotaSettings.windowReset', { window: window.label }),
        value: window.reset,
      })
    }
  }
  if (nextRefreshDisplay) {
    times.push({
      key: 'refresh',
      label: t('accounts.status.refreshRetry'),
      value: nextRefreshDisplay,
    })
  }
  const hasDetail = proxyPaused
    || status === 'error'
    || status === 'rate_limited'
    || status === 'quota_paused'
    || isBackoff
    || modelRateLimits.length > 0
    || (status === 'quota_exhausted' && limitedGroups.length > 0)
  const retry = nextRefreshDisplay
    ? t('accounts.status.nextAttempt', { nextRefreshDisplay })
    : ''
  const triggerLabel = t('accounts.status.clickOrFocusToViewDetails', {
    title: title === label
      ? label
      : `${label} · ${title}`,
    description: [
      description,
      ...limitedGroups.map(group => group.label),
      ...modelRateLimits.map(limit => limit.model),
    ].filter(Boolean).join(' · '),
    retry,
  })

  return {
    statusStyle: statusStyles[statusTones[status]],
    label,
    title,
    description,
    recoveryHint,
    icon,
    hasDetail,
    errorText: input.errorMessage || null,
    times,
    limitedGroups,
    modelRateLimits,
    protectionRules: isProtected
      ? input.protectionRules
      : [],
    triggerLabel,
  }
}
