import { computed } from 'vue'
import { t } from '@/i18n'

export const rotationOptions = computed(() => ([
  {
    label: t('settings.rotation.smartLabel'),
    value: 'smart',
    description: t('settings.rotation.smartDescription'),
  },

  {
    label: t('settings.rotation.quotaResetLabel'),
    value: 'quota_reset_priority',
    description: t('settings.rotation.quotaResetDescription'),
  },
  {
    label: t('settings.rotation.roundRobinLabel'),
    value: 'round_robin',
    description: t('settings.rotation.roundRobinDescription'),
  },
  {
    label: t('settings.rotation.stickyLabel'),
    value: 'sticky',
    description: t('settings.rotation.stickyDescription'),
  },
] as const))

export const settingsLimits = {
  openaiWebsocketPool: {
    maxAgeMs: { min: 1, max: Number.MAX_SAFE_INTEGER },
    maxConnecting: { min: 1, max: 4_294_967_295 },
    fastPathBudgetMs: { min: 1, max: 15_000 },
    idleTimeoutMs: { min: 1, max: Number.MAX_SAFE_INTEGER },
    streamIdleTimeoutMs: { min: 0, max: Number.MAX_SAFE_INTEGER },
    chatCompletionsIncrementalMinBytes: { min: 1, max: 536_870_912 },
  },
  accountErrorProtection: {
    threshold: { min: 2, max: 1000 },
    windowSeconds: { min: 60, max: 3600 },
    durationSeconds: { min: 300, max: 604800 },
  },
  refreshMarginSeconds: { min: 0, max: Number.MAX_SAFE_INTEGER },
  refreshConcurrency: { min: 0, max: 4_294_967_295 },
  maxConcurrentPerAccount: { min: 0, max: 4_294_967_295 },
  openaiGuardianReservedConcurrency: { min: 0, max: 4_294_967_295 },
  maxAccountRotations: { min: 0, max: 31 },
  maxSameAccountRetries: { min: 0, max: 31 },
  sessionAffinityTtlHours: { min: 1, max: 720 },
  queueCapacity: { min: 0, max: 1000 },
  queueTimeoutSeconds: { min: 1, max: 120 },
  maxRetryAfterSeconds: { min: 0, max: 4_294_967_295 },
  quotaResetToleranceMinutes: { min: 0, max: 1440 },
  resetCreditLeadMinutes: { min: 1, max: 1440 },
  resetCreditMaxWeeklyRemainingPercent: { min: 0, max: 100 },
  responsesMaxDecompressedBodyMiB: {
    min: 1,
    max: Math.floor(Number.MAX_SAFE_INTEGER / 1024 / 1024),
  },
  usageRetentionDays: { min: 1 },
} as const
