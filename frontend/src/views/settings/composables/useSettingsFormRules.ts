import type { FormRule, FormRules } from '@codex-proxy/ui'
import type { useSettingsForm } from './useSettingsForm'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { protectionPolicyError, trimProtectionText } from '../components/error-protection/policy'
import { settingsLimits } from '../constants'
import { validWarmupPrompts } from '../utils/providerSettings'
import { isSemver } from '../utils/version'

type SettingsForm = ReturnType<typeof useSettingsForm>['form']

export function useSettingsFormRules(form: () => SettingsForm) {
  const { t } = useI18n({ useScope: 'global' })
  const integer = ({ min, max }: { min: number, max?: number }, message: string): FormRule => ({
    type: 'integer',
    required: true,
    min,
    max,
    message,
    trigger: ['blur', 'change'],
  })
  const version = (): FormRule => ({
    transform: value => value.trim(),
    validator: (_rule, value) => !value || isSemver(value),
    message: t('settings.form.enterStandardSemverForExample'),
    trigger: ['blur', 'change'],
  })

  const encoder = new TextEncoder()
  const validModel = (model: string) => model === model.trim() && encoder.encode(model).length <= 128 && /^\P{Cc}+$/u.test(model)
  const cronRules = (enabled: boolean): FormRule[] => [
    {
      validator: (_rule, expressions: string[]) => (!enabled || expressions.length > 0)
        && expressions.every(expression => /^[^\s;]+(?: +[^\s;]+){4}$/u.test(expression)),
      message: t('settings.form.invalidWarmupCron'),
      trigger: ['blur', 'change'],
    },
    {
      validator: (_rule, expressions: string[]) => encoder.encode(expressions.join(';')).length <= 255,
      message: t('settings.form.warmupCronTooLong'),
      trigger: ['blur', 'change'],
    },
  ]
  const promptsRule = (): FormRule => ({
    validator: (_rule, prompts: string[]) => validWarmupPrompts(prompts),
    message: t('settings.form.invalidWarmupPrompts'),
    trigger: ['blur', 'change'],
  })

  function protectionRules(scope: 'accountErrorProtection' | 'sessionErrorProtection'): FormRules<SettingsForm> {
    const limits = settingsLimits.errorProtection
    const message = t('settings.form.invalidProtectionSettings')
    return {
      [`${scope}.threshold`]: integer(limits.threshold, message),
      [`${scope}.windowSeconds`]: integer(limits.windowSeconds, message),
      [`${scope}.durationSeconds`]: integer(limits.durationSeconds, message),
      [`${scope}.rules`]: {
        // 子字段保留输入校验，整组完整性只在提交时检查
        trigger: [],
        validator: () => {
          const error = protectionPolicyError(form()[scope])
          return error
            ? new Error(error)
            : true
        },
      },
    }
  }

  return computed<FormRules<SettingsForm>>(() => ({
    'openaiWebsocketPool.maxAgeMs': integer(settingsLimits.openaiWebsocketPool.maxAgeMs, t('settings.websocketPool.invalidPositive')),
    'openaiWebsocketPool.maxConnecting': integer(settingsLimits.openaiWebsocketPool.maxConnecting, t('settings.websocketPool.invalidPositive')),
    'openaiWebsocketPool.fastPathBudgetMs': integer(settingsLimits.openaiWebsocketPool.fastPathBudgetMs, t('settings.websocketPool.invalidBudget')),
    'openaiWebsocketPool.idleTimeoutMs': integer(settingsLimits.openaiWebsocketPool.idleTimeoutMs, t('settings.websocketPool.invalidPositive')),
    'openaiWebsocketPool.streamIdleTimeoutMs': integer(settingsLimits.openaiWebsocketPool.streamIdleTimeoutMs, t('settings.websocketPool.invalidTimeout')),
    'refreshMarginSeconds': integer(settingsLimits.refreshMarginSeconds, t('settings.form.invalidRefreshSettings')),
    'refreshConcurrency': integer(settingsLimits.refreshConcurrency, t('settings.form.invalidRefreshSettings')),
    'maxConcurrentPerAccount': integer(settingsLimits.maxConcurrentPerAccount, t('settings.form.invalidConcurrency')),
    'maxRpmPerAccount': integer(settingsLimits.maxRpmPerAccount, t('settings.form.invalidRpm')),
    'openaiGuardianReservedConcurrency': integer(settingsLimits.openaiGuardianReservedConcurrency, t('settings.form.invalidReviewConcurrency')),
    'accountAffinity': {
      required: true,
      trigger: 'change',
      message: t('settings.form.requiredSettings'),
    },
    'maxAccountRotations': integer(settingsLimits.maxAccountRotations, t('settings.form.invalidSwitchLimit')),
    'maxSameAccountRetries': integer(settingsLimits.maxSameAccountRetries, t('settings.form.invalidSameAccountRetries')),
    'sessionAffinityTtlHours': integer(settingsLimits.sessionAffinityTtlHours, t('settings.form.invalidAffinityDuration')),
    'maxWaitingPerKey': integer(settingsLimits.queueCapacity, t('settings.form.invalidQueueSettings')),
    'maxWaitingPerAccount': integer(settingsLimits.queueCapacity, t('settings.form.invalidQueueSettings')),
    'keyQueueTimeoutSeconds': integer(settingsLimits.queueTimeoutSeconds, t('settings.form.invalidQueueSettings')),
    'accountQueueTimeoutSeconds': integer(settingsLimits.queueTimeoutSeconds, t('settings.form.invalidQueueSettings')),
    'maxRetryAfterSeconds': integer(settingsLimits.maxRetryAfterSeconds, t('settings.form.invalidRetryAfterLimit')),
    'overloadRetryDelaysSeconds': {
      validator: (_rule, delays: string[]) => delays.every(delay => /^\d+$/u.test(delay)),
      message: t('settings.form.invalidOverloadRetryDelays'),
      trigger: ['blur', 'change'],
    },
    'responsesMaxDecompressedBodyMiB': integer(settingsLimits.responsesMaxDecompressedBodyMiB, t('settings.form.invalidBodyLimit')),
    'resetCreditLeadMinutes': integer(settingsLimits.resetCreditLeadMinutes, t('settings.form.invalidResetLeadTime')),
    'resetCreditMaxWeeklyRemainingPercent': {
      ...integer(settingsLimits.resetCreditMaxWeeklyRemainingPercent, t('settings.form.invalidQuotaThreshold')),
      required: false,
    },
    'usageRetentionDays': integer(settingsLimits.usageRetentionDays, t('settings.form.invalidRetention')),
    'minCodexDesktopVersion': version(),
    'minCodexCliVersion': version(),
    'accountWarmupCron': cronRules(form().accountWarmupEnabled),
    'accountWarmupModel': [
      {
        required: form().accountWarmupEnabled,
        whitespace: true,
        trigger: ['blur', 'change'],
        message: t('settings.form.warmupModelRequired'),
      },
      {
        validator: (_rule, model: string) => !model.trim() || validModel(model.trim()),
        trigger: ['blur', 'change'],
        message: t('settings.form.invalidWarmupModel'),
      },
    ],
    'providerSettings.antigravity.warmupCron': cronRules(form().providerSettings.antigravity.warmupEnabled),
    'providerSettings.antigravity.warmupModels': [
      {
        validator: (_rule, models: string[]) => !form().providerSettings.antigravity.warmupEnabled || models.length > 0,
        trigger: ['blur', 'change'],
        message: t('settings.form.warmupModelRequired'),
      },
      {
        validator: (_rule, models: string[]) => models.length <= 16 && new Set(models).size === models.length,
        trigger: ['blur', 'change'],
        message: t('settings.form.invalidWarmupModels'),
      },
      {
        validator: (_rule, models: string[]) => models.every(validModel),
        trigger: ['blur', 'change'],
        message: t('settings.form.invalidWarmupModel'),
      },
    ],
    'providerSettings.openai.warmupPrompts': promptsRule(),
    'providerSettings.antigravity.warmupPrompts': promptsRule(),
    ...protectionRules('accountErrorProtection'),
    ...protectionRules('sessionErrorProtection'),
    'sessionErrorProtection.message': {
      transform: trimProtectionText,
      required: true,
      pattern: /^\P{Cc}+$/u,
      max: 1024,
      trigger: ['blur', 'change'],
      message: t('settings.errorProtection.invalidMessage'),
    },
    'accountErrorProtection.probeModel': [
      {
        pattern: /^\P{Cc}*$/u,
        trigger: ['blur', 'change'],
        message: t('settings.form.invalidProbeModel'),
      },
      {
        max: 128,
        transform: trimProtectionText,
        trigger: ['blur', 'change'],
        message: t('settings.form.invalidProbeModel'),
      },
    ],
  }))
}
