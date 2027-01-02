<script setup lang="ts">
import type { BuiltinProvider } from '@/providers/catalog'
import { ZAlert, ZButton, ZConfigProvider, ZConfirmDialog, ZForm, ZIconButton, ZPageHeader, ZSegmented } from '@codex-proxy/ui'

import { Save, Undo2 } from '@lucide/vue'

import { computed, nextTick, reactive, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute, useRouter } from 'vue-router'
import ProviderSelect from '@/components/ProviderSelect.vue'

import ProviderRequestProfilesEditor from '@/components/request-profile/index.vue'

import { isBuiltinProvider, PROVIDER_IDS } from '@/providers/catalog'
import AccountAffinityCard from './components/AccountAffinityCard.vue'
import AccountLimitCard from './components/AccountLimitCard.vue'
import AccountWarmupCard from './components/AccountWarmupCard.vue'
import AntigravityQueryCard from './components/AntigravityQueryCard.vue'
import SettingsBackupSection from './components/backup/index.vue'
import ClientVersionSettings from './components/client-version/index.vue'
import ErrorProtectionCard from './components/error-protection/index.vue'
import GuardianReviewCard from './components/GuardianReviewCard.vue'
import ModelAliasesCard from './components/ModelAliasesCard.vue'
import OpenAiRequestCard from './components/OpenAiRequestCard.vue'
import PricingSection from './components/pricing/index.vue'
import PrivacyPolicyCard from './components/privacy/index.vue'
import PromptRewriteRulesCard from './components/prompt-rewrite/index.vue'
import RequestHistoryCard from './components/RequestHistoryCard.vue'
import RequestLocationCard from './components/RequestLocationCard.vue'
import RequestQueueCard from './components/RequestQueueCard.vue'
import ResetCreditCard from './components/ResetCreditCard.vue'
import ResponseBodyLimitCard from './components/ResponseBodyLimitCard.vue'
import RetryPolicyCard from './components/RetryPolicyCard.vue'
import RotationStrategyCard from './components/RotationStrategyCard.vue'
import SettingsAccessSection from './components/settings-access/index.vue'
import SettingsReviewDialog from './components/SettingsReviewDialog.vue'
import TokenRefreshCard from './components/TokenRefreshCard.vue'
import WebSocketPoolCard from './components/WebSocketPoolCard.vue'
import { useSettingsForm } from './composables/useSettingsForm'
import { useSettingsFormRules } from './composables/useSettingsFormRules'
import { useSettingsLeaveGuard } from './composables/useSettingsLeaveGuard'
import { useSettingsValidation } from './composables/useSettingsValidation'
import { rotationOptions } from './constants'

const { t } = useI18n({ useScope: 'global' })

const route = useRoute()
const router = useRouter()
const sectionOptions = computed(() => ([
  {
    label: t('settings.page.tabs.runtime'),
    value: 'runtime',
  },
  {
    label: t('settings.page.tabs.upstream'),
    value: 'upstream',
  },
  {
    label: t('settings.page.tabs.pricing'),
    value: 'pricing',
  },
  {
    label: t('settings.page.tabs.backups'),
    value: 'backup',
  },
]))
const section = computed(() => {
  switch (route.name) {
    case 'settings-upstream': return 'upstream'
    case 'settings-pricing': return 'pricing'
    case 'settings-backup': return 'backup'
    default: return 'runtime'
  }
})
const isBasicSection = computed(() => section.value !== 'pricing' && section.value !== 'backup')
const visited = reactive(new Set<string>())
const settingsVisited = shallowRef(false)
const provider = shallowRef<BuiltinProvider>(PROVIDER_IDS[0]!)

function switchSection(value = 'runtime', selectedProvider = provider.value) {
  return router.push({
    path: value === 'runtime'
      ? '/settings'
      : `/settings/${value}`,
    query: value === 'upstream'
      ? { provider: selectedProvider }
      : undefined,
  })
}

function switchProvider(value: BuiltinProvider) {
  return switchSection('upstream', value)
}

watch(() => route.query.provider, (value) => {
  if (typeof value === 'string' && isBuiltinProvider(value))
    provider.value = value
}, { immediate: true })

const {
  loading,
  saving,
  detectingLocation,
  hasChanges,
  review,
  reviewPending,
  confirmReview,
  resetSettings,
  error,
  form,
  formModel,
  mappings,
  responsesMaxDecompressedBodyMiBValue,
  saveSettings,
  loadSettings,
  smartSchedulingDefaults,
  quotaResetWindowWeightsDefaults,
  maxConcurrentPerAccountValue,
  maxRpmPerAccountValue,
  maxAccountRotationsValue,
  maxSameAccountRetriesValue,
  sessionAffinityTtlHoursValue,
  maxWaitingPerKeyValue,
  maxWaitingPerAccountValue,
  keyQueueTimeoutSecondsValue,
  accountQueueTimeoutSecondsValue,
  maxRetryAfterSecondsValue,
  usageRetentionDaysValue,
  resetCreditLeadMinutesValue,
  resetCreditMaxWeeklyRemainingPercentValue,
  detectLocation,
  addMapping,
  updateMapping,
  removeMapping,
  refreshMarginSecondsValue,
  refreshConcurrencyValue,
  openaiGuardianReservedConcurrencyValue,
} = useSettingsForm()
const disabled = computed(() => saving.value || loading.value || detectingLocation.value || !!error.value || !!review.value)
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const localRules = useSettingsFormRules(() => form)
const { issues, onValidationError, markFields, clearIssues, serverRules } = useSettingsValidation(formModel, formRef)
const rules = computed(() => ({
  ...localRules.value,
  ...serverRules.value,
}))
const summary = useTemplateRef<HTMLElement>('summary')

const protectionCard = useTemplateRef<InstanceType<typeof ErrorProtectionCard>>('protectionCard')

async function focusField(path: string) {
  protectionCard.value?.showField(path)
  const field = formRef.value?.getField(path)
  const target = field?.$el?.closest('[data-settings-section]')?.getAttribute('data-settings-section')
  const targetProvider = field?.$el?.closest('[data-settings-provider]')?.getAttribute('data-settings-provider')
  if (target) {
    await switchSection(target, targetProvider && isBuiltinProvider(targetProvider)
      ? targetProvider
      : provider.value)
  }
  await nextTick()
  field?.scrollIntoView({ block: 'center' })
  field?.focus()
}

async function requestSave() {
  if (disabled.value || (!hasChanges.value && !reviewPending.value))
    return
  clearIssues()
  if (reviewPending.value) {
    await saveSettings(onValidationError)
    return
  }
  await formRef.value?.validate(async (valid, errors) => {
    if (!valid) {
      const path = Object.keys(errors ?? {})[0]
      if (path)
        await focusField(path)
      return
    }
    await saveSettings(onValidationError)
    if (!issues.value.length)
      return
    // 服务端校验整份设置，包括尚未访问、未挂载的分区。
    visited.add('runtime')
    visited.add('upstream')
    const path = await markFields()
    if (path)
      await focusField(path)
    else
      summary.value?.focus()
  })
}

function resetForm() {
  resetSettings()
  clearIssues()
  formRef.value?.clearValidate()
}

function applyReview(choices: Record<string, string>) {
  confirmReview(choices)
  formRef.value?.clearValidate()
}

const backupSection = useTemplateRef<InstanceType<typeof SettingsBackupSection>>('backupSection')
const hasUnsavedChanges = computed(() => hasChanges.value || !!backupSection.value?.hasChanges)
const { showLeaveConfirm, confirmLeave, finishLeave } = useSettingsLeaveGuard(hasUnsavedChanges)

watch(section, (value) => {
  visited.add(value)
  if (isBasicSection.value && !settingsVisited.value) {
    settingsVisited.value = true
    void loadSettings()
  }
}, { immediate: true })

watch(() => !loading.value && route.hash === '#reset-credits', async (ready) => {
  if (!ready)
    return
  if (section.value !== 'upstream' || provider.value !== 'openai') {
    await router.replace({
      path: '/settings/upstream',
      query: { provider: 'openai' },
      hash: '#reset-credits',
    })
  }
  await nextTick()
  document.getElementById('reset-credits')?.scrollIntoView({ block: 'start' })
}, { immediate: true })
</script>

<template>
  <ZConfigProvider :form="{ showOverflowTooltip: true }">
    <div class="@container/settings w-full" :class="section === 'pricing' ? 'flex h-page flex-none! flex-col' : undefined">
      <ZPageHeader :title="t('navigation.settings')" :description="t('settings.page.description')" />

      <div class="mt-4 flex min-h-z-control shrink-0 flex-wrap items-center justify-between gap-3">
        <ZSegmented
          :model-value="section"
          :aria-label="t('settings.page.sectionsLabel')"
          class="w-full @lg/settings:w-auto @max-sm/settings:[&>button]:px-1"
          :options="sectionOptions"
          @update:model-value="switchSection"
        />
        <ProviderSelect v-if="section === 'upstream'" :model-value="provider" display="label" class="w-full @sm/settings:w-auto @max-sm/settings:[&>button]:px-2" :aria-label="t('settings.page.providerLabel')" :disabled="disabled" @update:model-value="switchProvider" />
        <div v-if="isBasicSection || hasChanges || reviewPending" class="ml-auto flex items-center justify-end gap-2">
          <span v-if="hasChanges" class="mr-1 size-1.5 shrink-0 rounded-full bg-z-warning" aria-hidden="true" />
          <ZIconButton v-if="hasChanges" :aria-label="t('settings.page.undoAllBasicSettingsChanges')" :disabled="disabled" @click="resetForm">
            <Undo2 class="size-4" />
          </ZIconButton>
          <ZButton type="primary" :loading="saving" :disabled="disabled || (!hasChanges && !reviewPending)" @click="requestSave">
            <template #icon>
              <Save class="size-4" />
            </template>
            {{ reviewPending ? t('settings.review.title') : saving ? t('settings.backup.schedule.saving') : t('settings.page.saveChanges') }}
          </ZButton>
        </div>
      </div>

      <div v-if="issues.length" ref="summary" tabindex="-1" class="mt-4">
        <ZAlert type="error" :title="t('errors.validation.summary')" :closable="false" show-icon>
          <ul class="m-0 grid list-none gap-1 p-0">
            <li v-for="(issue, index) in issues" :key="index" class="break-all">
              <ZButton v-if="issue.linked" link @click="focusField(issue.path)">
                {{ issue.label }}
              </ZButton>
              <span v-else>{{ issue.label }}</span>
              {{ issue.message }}
            </li>
          </ul>
        </ZAlert>
      </div>
      <SettingsReviewDialog v-if="review" :uncertain="reviewPending === 'unknown'" :changes="review.changes" @cancel="review = undefined" @confirm="applyReview" />
      <ZForm v-if="settingsVisited" v-show="isBasicSection" ref="formElement" :model="formModel" :rules="rules" :validate-on-rule-change="false" novalidate class="mt-5 w-full gap-5" @submit="requestSave">
        <fieldset :disabled="disabled" class="m-0 grid min-w-0 gap-5 border-0 p-0" :aria-label="t('settings.page.basicSettings')">
          <div
            v-if="visited.has('runtime')"
            v-show="section === 'runtime'"
            data-settings-section="runtime"
            class="grid min-w-0 gap-5"
          >
            <!-- 中缝对齐下面重试区的第一道列缝，偏移量为 (卡片间距 5 + 内边距 5.5 - 两道列缝 9) / 3 -->
            <div class="grid min-w-0 gap-x-4.5 gap-y-5 @min-[54rem]/settings:grid-cols-[calc(200%/3+var(--spacing)/2)_minmax(0,1fr)]">
              <RotationStrategyCard
                v-model="form.rotationStrategy"
                v-model:smart-scheduling="form.smartScheduling"
                v-model:quota-reset-window-weights="form.quotaResetWindowWeights"
                :smart-defaults="smartSchedulingDefaults"
                :quota-reset-defaults="quotaResetWindowWeightsDefaults"
                :disabled="disabled"
                :options="rotationOptions"
              />
              <AccountLimitCard
                v-model:max-concurrent-per-account="maxConcurrentPerAccountValue"
                v-model:max-rpm-per-account="maxRpmPerAccountValue"
              />
            </div>
            <div class="grid min-w-0 gap-5 @5xl/settings:grid-cols-2">
              <RequestQueueCard
                v-model:max-waiting-per-key="maxWaitingPerKeyValue"
                v-model:max-waiting-per-account="maxWaitingPerAccountValue"
                v-model:key-queue-timeout-seconds="keyQueueTimeoutSecondsValue"
                v-model:account-queue-timeout-seconds="accountQueueTimeoutSecondsValue"
                v-model:switch-account-on-queue-failure="form.switchAccountOnQueueFailure"
              />
              <RetryPolicyCard
                v-model:max-retry-after-seconds="maxRetryAfterSecondsValue"
                v-model:overload-wait-action="form.overloadWaitAction"
                v-model:overload-retry-delays-seconds="form.overloadRetryDelaysSeconds"
                v-model:max-account-rotations="maxAccountRotationsValue"
                v-model:max-same-account-retries="maxSameAccountRetriesValue"
              />
            </div>
            <div class="grid min-w-0 gap-5 @6xl/settings:grid-cols-2">
              <AccountAffinityCard
                v-model="form.accountAffinity"
                v-model:migrate-session-on-account-loss="form.migrateSessionOnAccountLoss"
                v-model:ttl-hours="sessionAffinityTtlHoursValue"
                :disabled="disabled"
              />
              <TokenRefreshCard v-model:refresh-margin-seconds="refreshMarginSecondsValue" v-model:refresh-concurrency="refreshConcurrencyValue" />
              <ErrorProtectionCard
                ref="protectionCard"
                v-model:account="form.accountErrorProtection"
                v-model:session="form.sessionErrorProtection"
                class="col-span-full"
                :disabled="disabled"
              />
              <PromptRewriteRulesCard v-model="form.promptRewriteRules" :ready="!loading && !error" :disabled="disabled" class="col-span-full" />
              <ModelAliasesCard
                :mappings="mappings"
                :loading="loading"
                class="col-span-full"
                @add-mapping="addMapping"
                @update-mapping="updateMapping"
                @remove-mapping="removeMapping"
              />
              <RequestHistoryCard v-model="usageRetentionDaysValue" />
              <ResponseBodyLimitCard v-model="responsesMaxDecompressedBodyMiBValue" />
            </div>
          </div>

          <div
            v-if="visited.has('upstream')"
            v-show="section === 'upstream'"
            data-settings-section="upstream"
            class="grid min-w-0 gap-5"
          >
            <template v-for="providerId in PROVIDER_IDS" :key="providerId">
              <div
                v-show="provider === providerId"
                :data-settings-provider="providerId"
                class="grid min-w-0 gap-5"
                :class="providerId === 'antigravity' ? '@3xl/settings:grid-cols-2' : '@6xl/settings:grid-cols-2'"
              >
                <ProviderRequestProfilesEditor
                  v-model="form.providerRequestProfiles"
                  class="col-span-full"
                  :provider="providerId"
                  :active="section === 'upstream' && provider === providerId"
                  :disabled="disabled"
                />
                <template v-if="providerId === 'antigravity'">
                  <AccountWarmupCard
                    v-model:enabled="form.providerSettings.antigravity.warmupEnabled"
                    v-model:cron="form.providerSettings.antigravity.warmupCron"
                    v-model:models="form.providerSettings.antigravity.warmupModels"
                    v-model:prompts="form.providerSettings.antigravity.warmupPrompts"
                    provider="antigravity"
                    :disabled="disabled"
                  />
                  <AntigravityQueryCard
                    v-model="form.providerSettings.antigravity.backgroundRefresh"
                    :disabled="disabled"
                  />
                </template>
                <template v-if="providerId === 'openai'">
                  <RequestLocationCard
                    v-model="form.requestLocation"
                    v-model:enabled="form.requestLocationEnabled"
                    :disabled="disabled"
                    :detecting-location="detectingLocation"
                    @detect-location="detectLocation"
                  />
                  <OpenAiRequestCard
                    v-model:request-country="form.openaiRequestSettings.requestCountry"
                    v-model:correlation-scope="form.openaiRequestSettings.correlationScope"
                    v-model:residency="form.openaiRequestSettings.residency"
                    v-model:account-routing-override="form.openaiRequestSettings.accountRoutingOverride"
                    :disabled="disabled"
                  />
                  <WebSocketPoolCard v-model="form.openaiWebsocketPool" :disabled="disabled" class="col-span-full" />
                  <GuardianReviewCard
                    v-model="form.openaiRequestSettings.oauthGuardianReviewModel"
                    v-model:reserved-concurrency="openaiGuardianReservedConcurrencyValue"
                    :disabled="disabled"
                  />
                  <ResetCreditCard
                    v-model="resetCreditLeadMinutesValue"
                    v-model:mode="form.resetCreditMode"
                    v-model:max-weekly-remaining-percent="resetCreditMaxWeeklyRemainingPercentValue"
                  />
                  <AccountWarmupCard
                    v-model:enabled="form.accountWarmupEnabled"
                    v-model:cron="form.accountWarmupCron"
                    v-model:model="form.accountWarmupModel"
                    v-model:prompts="form.providerSettings.openai.warmupPrompts"
                    provider="openai"
                    :disabled="disabled"
                  />
                  <ClientVersionSettings
                    v-model:require-codex-client="form.requireCodexClient"
                    v-model:min-codex-desktop-version="form.minCodexDesktopVersion"
                    v-model:min-codex-cli-version="form.minCodexCliVersion"
                    :disabled="disabled"
                  />
                  <div class="col-span-full min-w-0">
                    <PrivacyPolicyCard v-model="form.codexPrivacyPolicy" :disabled="disabled" />
                  </div>
                </template>
              </div>
            </template>
          </div>
        </fieldset>
        <SettingsAccessSection
          v-if="visited.has('runtime')"
          v-show="section === 'runtime'"
          data-settings-section="runtime"
        />
      </ZForm>

      <SettingsBackupSection v-if="visited.has('backup')" v-show="section === 'backup'" ref="backupSection" class="mt-5" :active="section === 'backup'" />
      <PricingSection v-if="visited.has('pricing')" v-show="section === 'pricing'" class="mt-5 min-h-0 flex-1" />
      <ZConfirmDialog
        v-model="showLeaveConfirm"
        :title="t('settings.page.unsavedChanges.title')"
        :description="t('settings.page.unsavedChanges.description')"
        :confirm-text="t('settings.page.unsavedChanges.leave')"
        :cancel-text="t('settings.page.unsavedChanges.stay')"
        @confirm="confirmLeave"
        @closed="finishLeave"
      />
    </div>
  </ZConfigProvider>
</template>
