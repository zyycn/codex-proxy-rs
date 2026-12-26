import type { ProtectionDraft, SessionProtectionDraft } from '../components/error-protection/policy'
import type { rotationOptions } from '../constants'
import type { AccountAffinity, CodexPrivacyPolicy, OpenAiCorrelationScope, OpenAiRequestCountry, OverloadWaitAction, PromptRewriteRule, ProviderRequestProfiles, QuotaResetConfig, SmartSchedulingConfig } from '@/api'
import { cloneDeep, isEqual } from 'es-toolkit'
import { computed, reactive, ref, shallowRef } from 'vue'
import { detectRequestLocation, getSettings, updateSettings } from '@/api'

import { ApiError } from '@/api/request'
import { requestProfileChanges } from '@/components/request-profile/changes'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { normalizeRequestLocation } from '@/utils/location'
import { errorMessage } from '@/utils/operation'
import { trimProtectionText } from '../components/error-protection/policy'

export type ResetCreditMode = 'expiry' | 'weekly' | 'combined'
type RotationStrategy = (typeof rotationOptions.value)[number]['value']

const MIB = 1024 * 1024

export function useSettingsForm() {
  const loading = shallowRef(true)
  const saveAction = useAsyncAction()
  const saving = saveAction.loading
  const locationAction = useAsyncAction()
  const detectingLocation = locationAction.loading
  const error = shallowRef('')
  const mappings = ref<Array<{ requestedModel: string, upstreamModel: string }>>([])
  const smartSchedulingDefaults = shallowRef<SmartSchedulingConfig>()
  const quotaResetWindowWeightsDefaults = shallowRef<QuotaResetConfig>()
  const form = reactive({
    configRevision: 0,
    antigravityBackgroundRefresh: true,
    smartScheduling: undefined as SmartSchedulingConfig | undefined,
    quotaResetWindowWeights: undefined as QuotaResetConfig | undefined,
    providerRequestProfiles: {} as ProviderRequestProfiles,
    codexPrivacyPolicy: { enabled: false, onError: 'skip_rule', rules: [] } as CodexPrivacyPolicy,
    openaiWebsocketPool: {
      maxAgeMs: null as number | null,
      maxConnecting: null as number | null,
      fastPathBudgetMs: null as number | null,
      idleTimeoutMs: null as number | null,
      streamIdleTimeoutMs: null as number | null,
    },
    openaiRequestSettings: {
      requestCountry: { mode: 'default' } as OpenAiRequestCountry,
      correlationScope: 'client_account' as OpenAiCorrelationScope,
      oauthGuardianReviewModel: true,
      residency: '',
      accountRoutingOverride: '',
    },
    requestLocationEnabled: false,
    requestLocation: {
      country: '',
      region: '',
      city: '',
      timezone: '',
    },
    refreshMarginSeconds: null as number | null,
    refreshConcurrency: null as number | null,
    maxConcurrentPerAccount: null as number | null,
    maxRpmPerAccount: null as number | null,
    openaiGuardianReservedConcurrency: null as number | null,
    accountAffinity: '' as AccountAffinity | '',
    migrateSessionOnAccountLoss: true,
    maxAccountRotations: null as number | null,
    maxSameAccountRetries: null as number | null,
    sessionAffinityTtlHours: null as number | null,
    maxWaitingPerKey: null as number | null,
    maxWaitingPerAccount: null as number | null,
    keyQueueTimeoutSeconds: null as number | null,
    accountQueueTimeoutSeconds: null as number | null,
    switchAccountOnQueueFailure: false,
    maxRetryAfterSeconds: null as number | null,
    overloadWaitAction: 'switch_account' as OverloadWaitAction,
    overloadRetryDelaysSeconds: [] as string[],
    responsesMaxDecompressedBodyMiB: null as number | null,

    rotationStrategy: '' as RotationStrategy | '',
    requireCodexClient: false,
    minCodexDesktopVersion: '',
    minCodexCliVersion: '',
    usageRetentionDays: 31 as number | null,
    opsEventRetentionDays: 30,
    auditRetentionDays: 90,

    promptRewriteRules: [] as PromptRewriteRule[],
    accountErrorProtection: {
      enabled: false,
      rules: [],
      threshold: 12,
      windowSeconds: 600,
      durationSeconds: 7200,
      probeEnabled: true,
      probeModel: '',
    } as ProtectionDraft,
    sessionErrorProtection: {
      enabled: false,
      rules: [],
      threshold: 3,
      windowSeconds: 600,
      durationSeconds: 3600,
      message: 'This session is frozen. Try again in {remaining_seconds} seconds',
    } as SessionProtectionDraft,
    accountWarmupEnabled: false,
    accountWarmupCron: [] as string[],
    accountWarmupModel: '',
    resetCreditMode: 'expiry' as ResetCreditMode,
    resetCreditLeadMinutes: 10 as number | null,
    resetCreditMaxWeeklyRemainingPercent: null as number | null,
  })

  function snapshot() {
    return cloneDeep({ form, mappings: mappings.value })
  }

  const saved = shallowRef<ReturnType<typeof snapshot>>()
  const hasChanges = computed(() => saved.value !== undefined
    && !isEqual({ form, mappings: mappings.value }, saved.value))

  function resetSettings() {
    if (!saved.value || saving.value || detectingLocation.value)
      return
    const initial = cloneDeep(saved.value)
    Object.assign(form, initial.form)
    mappings.value = initial.mappings
  }

  function numericModel(key: 'resetCreditMaxWeeklyRemainingPercent' | 'resetCreditLeadMinutes' | 'refreshMarginSeconds' | 'refreshConcurrency' | 'maxConcurrentPerAccount' | 'maxRpmPerAccount' | 'openaiGuardianReservedConcurrency' | 'maxAccountRotations' | 'maxSameAccountRetries' | 'sessionAffinityTtlHours' | 'maxWaitingPerKey' | 'maxWaitingPerAccount' | 'keyQueueTimeoutSeconds' | 'accountQueueTimeoutSeconds' | 'maxRetryAfterSeconds' | 'responsesMaxDecompressedBodyMiB' | 'usageRetentionDays') {
    return computed({
      get: () => (form[key] === null
        ? ''
        : String(form[key])),
      set: (value: string) => {
        if (!value.trim()) {
          form[key] = null
          return
        }
        const parsed = Number(value)
        form[key] = Number.isFinite(parsed)
          ? parsed
          : null
      },
    })
  }

  const refreshMarginSecondsValue = numericModel('refreshMarginSeconds')
  const refreshConcurrencyValue = numericModel('refreshConcurrency')
  const maxConcurrentPerAccountValue = numericModel('maxConcurrentPerAccount')
  const maxRpmPerAccountValue = numericModel('maxRpmPerAccount')
  const openaiGuardianReservedConcurrencyValue = numericModel('openaiGuardianReservedConcurrency')
  const maxAccountRotationsValue = numericModel('maxAccountRotations')
  const maxSameAccountRetriesValue = numericModel('maxSameAccountRetries')
  const sessionAffinityTtlHoursValue = numericModel('sessionAffinityTtlHours')
  const maxWaitingPerKeyValue = numericModel('maxWaitingPerKey')
  const maxWaitingPerAccountValue = numericModel('maxWaitingPerAccount')
  const responsesMaxDecompressedBodyMiBValue = numericModel('responsesMaxDecompressedBodyMiB')
  const resetCreditLeadMinutesValue = numericModel('resetCreditLeadMinutes')
  const resetCreditMaxWeeklyRemainingPercentValue = numericModel('resetCreditMaxWeeklyRemainingPercent')
  const usageRetentionDaysValue = numericModel('usageRetentionDays')
  const keyQueueTimeoutSecondsValue = numericModel('keyQueueTimeoutSeconds')
  const accountQueueTimeoutSecondsValue = numericModel('accountQueueTimeoutSeconds')
  const maxRetryAfterSecondsValue = numericModel('maxRetryAfterSeconds')

  function applySettings(data: Awaited<ReturnType<typeof getSettings>>) {
    form.codexPrivacyPolicy = cloneDeep(data.codexPrivacyPolicy)
    form.configRevision = data.configRevision
    form.antigravityBackgroundRefresh = data.providerSettings.antigravity?.backgroundRefresh !== false
    form.openaiWebsocketPool = { ...data.openaiWebsocketPool }
    form.openaiRequestSettings = {
      ...cloneDeep(data.openaiRequestSettings),
      residency: data.openaiRequestSettings.residency ?? '',
      accountRoutingOverride: data.openaiRequestSettings.accountRoutingOverride ?? '',
    }
    form.requestLocationEnabled = data.requestLocationEnabled
    form.requestLocation = { ...data.requestLocation }
    form.refreshMarginSeconds = data.refreshMarginSeconds
    form.refreshConcurrency = data.refreshConcurrency
    form.maxConcurrentPerAccount = data.maxConcurrentPerAccount
    form.maxRpmPerAccount = data.maxRpmPerAccount
    form.openaiGuardianReservedConcurrency = data.openaiGuardianReservedConcurrency
    form.accountAffinity = data.accountAffinity
    form.migrateSessionOnAccountLoss = data.migrateSessionOnAccountLoss
    form.maxAccountRotations = data.maxAccountRotations
    form.maxSameAccountRetries = data.maxSameAccountRetries
    form.sessionAffinityTtlHours = data.sessionAffinityTtlHours
    form.maxWaitingPerKey = data.maxWaitingPerKey
    form.maxWaitingPerAccount = data.maxWaitingPerAccount
    form.keyQueueTimeoutSeconds = data.keyQueueTimeoutSeconds
    form.accountQueueTimeoutSeconds = data.accountQueueTimeoutSeconds
    form.switchAccountOnQueueFailure = data.switchAccountOnQueueFailure
    form.maxRetryAfterSeconds = data.maxRetryAfterSeconds
    form.overloadWaitAction = data.overloadWaitAction
    form.overloadRetryDelaysSeconds = data.overloadRetryDelaysSeconds.map(String)
    form.responsesMaxDecompressedBodyMiB = data.responsesMaxDecompressedBodyBytes / MIB

    form.smartScheduling = { ...data.smartScheduling }
    form.quotaResetWindowWeights = { ...data.quotaResetWindowWeights }
    quotaResetWindowWeightsDefaults.value = { ...data.quotaResetWindowWeightsDefaults }
    smartSchedulingDefaults.value = { ...data.smartSchedulingDefaults }
    form.rotationStrategy = data.rotationStrategy
    form.requireCodexClient = data.requireCodexClient
    form.minCodexDesktopVersion = data.minCodexDesktopVersion ?? ''
    form.providerRequestProfiles = cloneDeep(data.providerRequestProfiles)
    form.minCodexCliVersion = data.minCodexCliVersion ?? ''
    form.usageRetentionDays = data.usageRetentionDays
    form.opsEventRetentionDays = data.opsEventRetentionDays
    form.auditRetentionDays = data.auditRetentionDays
    form.promptRewriteRules = cloneDeep(data.promptRewriteRules ?? [])
    form.sessionErrorProtection = cloneDeep(data.sessionErrorProtection)
    form.accountErrorProtection = {
      ...cloneDeep(data.accountErrorProtection),
      probeModel: data.accountErrorProtection.probeModel ?? '',
    }
    form.accountWarmupEnabled = data.accountWarmupEnabled
    form.accountWarmupCron = data.accountWarmupCron
      ? data.accountWarmupCron.split(';')
      : []
    form.accountWarmupModel = data.accountWarmupModel ?? ''
    form.resetCreditMode = data.resetCreditAlsoOnExpiry
      ? 'combined'
      : data.resetCreditOnLowWeeklyQuota ? 'weekly' : 'expiry'
    form.resetCreditLeadMinutes = data.resetCreditLeadMinutes
    form.resetCreditMaxWeeklyRemainingPercent = data.resetCreditMaxWeeklyRemainingPercent
    mappings.value = Object.entries(data.modelMappings).map(([requestedModel, upstreamModel]) => ({
      requestedModel,
      upstreamModel,
    }))
    saved.value = snapshot()
  }

  async function loadSettings(silent = false) {
    if (detectingLocation.value)
      return
    loading.value = true
    error.value = ''
    try {
      applySettings(await getSettings({ silent }))
    }
    catch (cause: unknown) {
      error.value = errorMessage(cause)
    }
    finally {
      loading.value = false
    }
  }

  async function detectLocation() {
    if (saving.value || loading.value || error.value)
      return
    await locationAction.run(async () => {
      const result = await detectRequestLocation()
      if (result.status === 'detected') {
        form.requestLocation = { ...result.location }
        form.requestLocationEnabled = true
        ZNotification.success({
          message: t('settings.form.exitLocationFilledIn'),
        })
      }
      else if (result.status === 'conflict') {
        ZNotification.warning({
          message: t('settings.form.ipv4AndIpv6ExportTimeZonesAre'),
        })
      }
      else {
        ZNotification.warning({
          message: result.status === 'failed'
            ? result.message
            : t('settings.form.unableToObtainExitLocation'),
        })
      }
    })
  }

  function addMapping() {
    mappings.value = [
      ...mappings.value,
      { requestedModel: '', upstreamModel: '' },
    ]
  }

  function updateMapping(index: number, key: 'requestedModel' | 'upstreamModel', value: string) {
    const rows = [...mappings.value]
    if (!rows[index])
      return
    rows[index] = { ...rows[index], [key]: value }
    mappings.value = rows
  }

  function removeMapping(index: number) {
    const rows = [...mappings.value]
    rows.splice(index, 1)
    mappings.value = rows
  }

  async function saveSettings() {
    const smartScheduling = form.smartScheduling
    const quotaResetWindowWeights = form.quotaResetWindowWeights
    if (!smartScheduling || !quotaResetWindowWeights)
      return
    const savedSettings = saved.value
    if (saving.value || loading.value || detectingLocation.value || !savedSettings)
      return
    const { refreshMarginSeconds, refreshConcurrency, maxConcurrentPerAccount, maxRpmPerAccount, openaiGuardianReservedConcurrency, accountAffinity, maxAccountRotations, maxSameAccountRetries, sessionAffinityTtlHours, rotationStrategy, maxWaitingPerKey, maxWaitingPerAccount, keyQueueTimeoutSeconds, accountQueueTimeoutSeconds, maxRetryAfterSeconds, responsesMaxDecompressedBodyMiB } = form
    const { resetCreditMaxWeeklyRemainingPercent, resetCreditLeadMinutes, usageRetentionDays } = form
    // 关闭时保留已保存的自定义值，未完成的草稿不阻止停止覆盖。
    const requestLocation = form.requestLocationEnabled
      ? normalizeRequestLocation(form.requestLocation)
      : savedSettings.form.requestLocation
    await saveAction.run(async () => {
      const result = await updateSettings({
        configRevision: savedSettings.form.configRevision,
        providerSettings: form.antigravityBackgroundRefresh === savedSettings.form.antigravityBackgroundRefresh
          ? {}
          : {
              antigravity: { backgroundRefresh: form.antigravityBackgroundRefresh },
            },
        providerRequestProfiles: requestProfileChanges(
          savedSettings.form.providerRequestProfiles,
          form.providerRequestProfiles,
        ),
        codexPrivacyPolicy: cloneDeep(form.codexPrivacyPolicy),
        openaiWebsocketPool: {
          maxAgeMs: form.openaiWebsocketPool.maxAgeMs ?? 0,
          maxConnecting: form.openaiWebsocketPool.maxConnecting ?? 0,
          fastPathBudgetMs: form.openaiWebsocketPool.fastPathBudgetMs ?? 0,
          idleTimeoutMs: form.openaiWebsocketPool.idleTimeoutMs ?? 0,
          streamIdleTimeoutMs: form.openaiWebsocketPool.streamIdleTimeoutMs ?? 0,
        },
        openaiRequestSettings: {
          oauthGuardianReviewModel: form.openaiRequestSettings.oauthGuardianReviewModel,
          correlationScope: form.openaiRequestSettings.correlationScope,
          requestCountry: form.openaiRequestSettings.requestCountry.mode === 'custom'
            ? {
                mode: 'custom',
                country: form.openaiRequestSettings.requestCountry.country.trim().toUpperCase(),
              }
            : { mode: form.openaiRequestSettings.requestCountry.mode },

          residency: form.openaiRequestSettings.residency || null,
          accountRoutingOverride: form.openaiRequestSettings.accountRoutingOverride || null,
        },
        requestLocationEnabled: form.requestLocationEnabled,
        requestLocation,
        modelMappings: Object.fromEntries(mappings.value.map(row => [
          row.requestedModel.trim(),
          row.upstreamModel.trim(),
        ])),
        refreshMarginSeconds: refreshMarginSeconds!,
        refreshConcurrency: refreshConcurrency!,
        maxConcurrentPerAccount: maxConcurrentPerAccount!,
        maxRpmPerAccount: maxRpmPerAccount!,
        openaiGuardianReservedConcurrency: openaiGuardianReservedConcurrency!,
        accountAffinity: accountAffinity as AccountAffinity,
        migrateSessionOnAccountLoss: form.migrateSessionOnAccountLoss,
        maxAccountRotations: maxAccountRotations!,
        maxSameAccountRetries: maxSameAccountRetries!,
        sessionAffinityTtlHours: sessionAffinityTtlHours!,
        maxWaitingPerKey: maxWaitingPerKey!,
        maxWaitingPerAccount: maxWaitingPerAccount!,
        keyQueueTimeoutSeconds: keyQueueTimeoutSeconds!,
        accountQueueTimeoutSeconds: accountQueueTimeoutSeconds!,
        switchAccountOnQueueFailure: form.switchAccountOnQueueFailure,
        maxRetryAfterSeconds: maxRetryAfterSeconds!,
        overloadWaitAction: form.overloadWaitAction,
        overloadRetryDelaysSeconds: form.overloadRetryDelaysSeconds.map(Number),
        responsesMaxDecompressedBodyBytes: responsesMaxDecompressedBodyMiB! * MIB,
        rotationStrategy: rotationStrategy as RotationStrategy,
        smartScheduling: { ...smartScheduling },
        quotaResetWindowWeights: { ...quotaResetWindowWeights },
        requireCodexClient: form.requireCodexClient,
        minCodexDesktopVersion: form.minCodexDesktopVersion.trim() || null,
        minCodexCliVersion: form.minCodexCliVersion.trim() || null,
        usageRetentionDays: usageRetentionDays!,
        opsEventRetentionDays: form.opsEventRetentionDays,
        auditRetentionDays: form.auditRetentionDays,
        promptRewriteRules: form.promptRewriteRules,
        sessionErrorProtection: {
          ...cloneDeep(form.sessionErrorProtection),
          threshold: form.sessionErrorProtection.threshold!,
          windowSeconds: form.sessionErrorProtection.windowSeconds!,
          durationSeconds: form.sessionErrorProtection.durationSeconds!,
          message: trimProtectionText(form.sessionErrorProtection.message),
        },
        accountErrorProtection: {
          ...cloneDeep(form.accountErrorProtection),
          threshold: form.accountErrorProtection.threshold!,
          windowSeconds: form.accountErrorProtection.windowSeconds!,
          durationSeconds: form.accountErrorProtection.durationSeconds!,
          probeModel: trimProtectionText(form.accountErrorProtection.probeModel) || null,
        },
        accountWarmupEnabled: form.accountWarmupEnabled,
        accountWarmupCron: form.accountWarmupCron.join(';'),
        accountWarmupModel: form.accountWarmupModel.trim() || null,
        resetCreditOnLowWeeklyQuota: form.resetCreditMode !== 'expiry',
        resetCreditAlsoOnExpiry: form.resetCreditMode === 'combined',
        resetCreditLeadMinutes: (form.resetCreditMode === 'weekly'
          ? savedSettings.form.resetCreditLeadMinutes
          : resetCreditLeadMinutes)!,
        resetCreditMaxWeeklyRemainingPercent,
      })
      applySettings(result)
      ZNotification.success({
        message: t('settings.form.settingsSaved'),
      })
    }, {
      onError: (cause) => {
        // 明确拒绝的请求保留草稿，执行结果未知时仍回读设置以同步已提交的版本
        if (cause instanceof ApiError && cause.status !== 409
          && (cause.kind !== 'api' || cause.status < 400 || cause.status >= 500)) {
          void loadSettings(true)
        }
      },
    })
  }

  return {
    loading,
    saving,
    detectingLocation,
    detectLocation,
    hasChanges,
    resetSettings,
    error,
    form,
    smartSchedulingDefaults,
    quotaResetWindowWeightsDefaults,
    mappings,
    addMapping,
    updateMapping,
    removeMapping,
    refreshMarginSecondsValue,
    refreshConcurrencyValue,
    maxConcurrentPerAccountValue,
    maxRpmPerAccountValue,
    openaiGuardianReservedConcurrencyValue,
    maxAccountRotationsValue,
    maxSameAccountRetriesValue,
    sessionAffinityTtlHoursValue,
    maxWaitingPerKeyValue,
    maxWaitingPerAccountValue,
    keyQueueTimeoutSecondsValue,
    accountQueueTimeoutSecondsValue,
    maxRetryAfterSecondsValue,
    responsesMaxDecompressedBodyMiBValue,
    usageRetentionDaysValue,
    resetCreditLeadMinutesValue,
    resetCreditMaxWeeklyRemainingPercentValue,
    saveSettings,
    loadSettings,
  }
}
