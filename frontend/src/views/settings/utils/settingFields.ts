import { t } from '@/i18n'
import { formatProviderLabel } from '@/providers/catalog'

const labels = new Map(Object.entries({
  'settings': 'page.basicSettings',
  'providerSettings.antigravity.backgroundRefresh': 'antigravityQueries.mode',
  'providerSettings.antigravity.warmupEnabled': 'warmup.enableWarmup',
  'providerSettings.antigravity.warmupCron': 'warmup.cronExpression',
  'providerSettings.antigravity.warmupModels': 'warmup.modelsLabel',
  'providerSettings.antigravity.warmupPrompts': 'warmup.promptsLabel',
  'providerSettings.openai.warmupPrompts': 'warmup.promptsLabel',
  'openaiWebsocketPool': 'websocketPool.title',
  'openaiRequestSettings': 'requestOptions.title',
  'openaiRequestSettings.requestCountry': 'location.requestCountry',
  'openaiRequestSettings.residency': 'requestOptions.residency',
  'openaiRequestSettings.accountRoutingOverride': 'requestOptions.accountRoutingOverride',
  'openaiRequestSettings.correlationScope': 'requestOptions.correlationScope',
  'openaiRequestSettings.oauthGuardianReviewModel': 'routing.oauthGuardianReviewModel',
  'openaiRequestSettings.requestCountry.country': 'location.customCountryCode',
  'requestLocationEnabled': 'location.enableLocationOverlay',
  'requestLocation': 'location.requestLocationOverride',
  'refreshMarginSeconds': 'tokenRefresh.leadTimeLabel',
  'refreshConcurrency': 'tokenRefresh.concurrencyLabel',
  'maxConcurrentPerAccount': 'concurrency.accountLimit.label',
  'maxRpmPerAccount': 'concurrency.accountRpm.label',
  'openaiGuardianReservedConcurrency': 'concurrency.autoReview.label',
  'accountAffinity': 'affinity.mode',
  'migrateSessionOnAccountLoss': 'affinity.accountLoss',
  'maxAccountRotations': 'affinity.maxAccountSwitches',
  'maxSameAccountRetries': 'concurrency.sameAccountRetries.label',
  'sessionAffinityTtlHours': 'affinity.duration',
  'maxWaitingPerKey': 'concurrency.keyQueueCapacity',
  'maxWaitingPerAccount': 'concurrency.accountQueueCapacity',
  'keyQueueTimeoutSeconds': 'concurrency.keyTimeout',
  'accountQueueTimeoutSeconds': 'concurrency.accountTimeout',
  'switchAccountOnQueueFailure': 'concurrency.queueFailure',
  'maxRetryAfterSeconds': 'concurrency.retryAfter.label',
  'overloadWaitAction': 'concurrency.overload.label',
  'overloadRetryDelaysSeconds': 'concurrency.overload.delays',
  'responsesMaxDecompressedBodyMiB': 'responseLimit.maximumSize',
  'rotationStrategy': 'rotation.title',
  'smartScheduling': 'rotation.smartSchedulingSettings',
  'quotaResetWindowWeights': 'rotation.quotaResetPrioritySettings',
  'requireCodexClient': 'clientVersion.requireCodexClient',
  'minCodexDesktopVersion': 'clientVersion.codexDesktopMinimumVersion',
  'minCodexCliVersion': 'clientVersion.codexCliMinimumVersion',
  'usageRetentionDays': 'retentionDays',
  'promptRewriteRules': 'promptRewrite.title',
  'accountErrorProtection': 'errorProtection.account',
  'sessionErrorProtection': 'errorProtection.session',
  'sessionErrorProtection.message': 'errorProtection.message',
  'accountErrorProtection.probeModel': 'errorProtection.recoveryProbeModel',
  'accountErrorProtection.probeEnabled': 'errorProtection.requireSuccessfulProbe',
  'accountWarmupEnabled': 'warmup.enableWarmup',
  'accountWarmupCron': 'warmup.cronExpression',
  'accountWarmupModel': 'warmup.modelLabel',
  'resetCreditMode': 'quotaReset.title',
  'resetCreditLeadMinutes': 'advanceUsageTimeMinutes',
  'resetCreditMaxWeeklyRemainingPercent': 'remainingWeeklyQuotaLimit',
  'providerRequestProfiles': 'clientProfile.clientIdentitySource',
  'codexPrivacyPolicy': 'privacy.privacyPolicy',
  'modelMappings': 'modelMapping',
}))

const protectionLabels = new Map(Object.entries({
  threshold: 'failureCountThreshold',
  windowSeconds: 'countValidity',
  durationSeconds: 'cooldownTime',
  rules: 'rules',
}))

export function settingLabel(path: string) {
  const [root = '', ...parts] = path.split('.')
  const key = labels.get(path)
  if (key && (root === 'providerSettings' || root.startsWith('accountWarmup'))) {
    const provider = root === 'providerSettings'
      ? parts[0]
      : 'openai'
    return `${formatProviderLabel(provider)} · ${t(`settings.${key}`)}`
  }
  if (key)
    return t(`settings.${key}`)
  if (root === 'openaiWebsocketPool' && parts.length === 1) {
    const label = t(`settings.websocketPool.${parts[0]}`)
    if (label)
      return label
  }
  const group = labels.get(root)
  if (group && (root === 'accountErrorProtection' || root === 'sessionErrorProtection')) {
    const detail = protectionLabels.get(parts[0] ?? '')
    if (detail)
      return `${t(`settings.${group}`)} · ${t(`settings.errorProtection.${detail}`)}`
  }
  return group
    ? `${t(`settings.${group}`)} · ${parts.join('.')}`
    : path
}

export function settingPath(pointer: string) {
  const path = pointer.slice(1).split('/').map(part => part.replaceAll('~1', '/').replaceAll('~0', '~')).join('.')
  if (/^providerSettings\.(?:openai|antigravity)\.warmup(?:Models|Prompts)\.\d+$/u.test(path))
    return path.slice(0, path.lastIndexOf('.'))
  switch (path) {
    case 'responsesMaxDecompressedBodyBytes': return 'responsesMaxDecompressedBodyMiB'
    case 'resetCreditAlsoOnExpiry':
    case 'resetCreditOnLowWeeklyQuota': return 'resetCreditMode'
    case 'accountErrorProtection':
    case 'sessionErrorProtection': return `${path}.rules`
    default: return path
  }
}
