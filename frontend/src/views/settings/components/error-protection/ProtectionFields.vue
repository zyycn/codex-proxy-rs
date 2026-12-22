<script setup lang="ts" generic="T extends ProtectionDraft | SessionProtectionDraft">
import type { ProtectionDraft, SessionProtectionDraft } from './policy'
import type { ProtectionRule } from '@/api'
import { ZFormItem, ZInput } from '@codex-proxy/ui'
import { Activity, Snowflake, Timer } from '@lucide/vue'
import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { generateRequestId } from '@/utils/operation'
import { settingsLimits } from '../../constants'
import { createProtectionCondition } from './policy'
import ProtectionRuleRow from './ProtectionRuleRow.vue'

const props = defineProps<{ disabled: boolean, scope: 'accountErrorProtection' | 'sessionErrorProtection' }>()

const { t } = useI18n({ useScope: 'global' })

const policy = defineModel<T>({ required: true })
const rulesItem = useTemplateRef<InstanceType<typeof ZFormItem>>('rulesItem')
const showErrors = computed(() => Boolean(rulesItem.value?.validateState))
watch(() => policy.value.rules, () => rulesItem.value?.clearValidate())
const expandedId = shallowRef<string | null>(null)

function update(patch: Partial<Pick<ProtectionDraft, 'threshold' | 'windowSeconds' | 'durationSeconds' | 'rules'>>) {
  if (!props.disabled) {
    policy.value = {
      ...policy.value,
      ...patch,
    }
  }
}

function numericModel(key: 'threshold' | 'windowSeconds' | 'durationSeconds') {
  return computed({
    get: () => policy.value[key] === null
      ? ''
      : String(policy.value[key]),
    set: (value: string) => update({
      [key]: value.trim() && Number.isFinite(Number(value))
        ? Number(value)
        : null,
    }),
  })
}

const threshold = numericModel('threshold')
const windowSeconds = numericModel('windowSeconds')
const durationSeconds = numericModel('durationSeconds')

function addRule() {
  const rule: ProtectionRule = {
    id: generateRequestId(),
    name: '',
    conditions: [
      createProtectionCondition(),
    ],
  }
  update({
    rules: [...policy.value.rules, rule],
  })
  expandedId.value = rule.id
}

function updateRule(rule: ProtectionRule) {
  update({
    rules: policy.value.rules.map(previous => previous.id === rule.id
      ? rule
      : previous),
  })
}

function removeRule(id: string) {
  update({
    rules: policy.value.rules.filter(rule => rule.id !== id),
  })
  if (expandedId.value === id)
    expandedId.value = null
}

defineExpose({ addRule })
</script>

<template>
  <div class="grid min-w-0 gap-4.5 @xl:grid-cols-2 @xl:items-end @5xl:grid-cols-4">
    <ZFormItem ref="rulesItem" :prop="`${scope}.rules`" class="col-span-full">
      <section class="grid min-w-0 gap-3" :aria-label="t('settings.errorProtection.rules')">
        <p v-if="!policy.rules.length" class="m-0 rounded-z bg-z-fill-quaternary px-4 py-4 text-z-sm text-z-text-tertiary">
          {{ t('settings.errorProtection.emptyRules') }}
        </p>
        <div v-else class="grid min-w-0 gap-2">
          <template v-for="(rule, index) in policy.rules" :key="rule.id">
            <span v-if="index > 0" class="pl-4 text-z-xs font-emphasis text-z-text-tertiary">{{ t('settings.errorProtection.or') }}</span>
            <ProtectionRuleRow
              :rule="rule"
              :expanded="expandedId === rule.id"
              :show-errors="showErrors"
              :disabled="disabled"
              @toggle="expandedId = expandedId === rule.id ? null : rule.id"
              @remove="removeRule(rule.id)"
              @update="updateRule"
            />
          </template>
        </div>
      </section>
    </ZFormItem>

    <ZFormItem
      :prop="`${scope}.threshold`" :show-message="policy.threshold !== null"
      :label="t('settings.errorProtection.failureCountThreshold')"
      :description="t('settings.errorProtection.thresholdHelp')"
    >
      <ZInput
        v-model="threshold"
        :disabled="disabled || !policy.enabled"
        :aria-label="t('settings.errorProtection.failureCountThreshold')"
        type="number"
        v-bind="settingsLimits.errorProtection.threshold"
        step="1"
      >
        <template #prefix>
          <Activity class="size-4" />
        </template>
        <template #suffix>
          <span class="text-z-sm">{{ t('settings.errorProtection.times') }}</span>
        </template>
      </ZInput>
    </ZFormItem>

    <ZFormItem
      :prop="`${scope}.windowSeconds`" :show-message="policy.windowSeconds !== null"
      :label="t('settings.errorProtection.countValidity')"
      :description="t('settings.errorProtection.windowHelp')"
    >
      <ZInput
        v-model="windowSeconds"
        :disabled="disabled || !policy.enabled"
        :aria-label="t('settings.errorProtection.countValiditySeconds')"
        type="number"
        v-bind="settingsLimits.errorProtection.windowSeconds"
        step="1"
      >
        <template #prefix>
          <Timer class="size-4" />
        </template>
        <template #suffix>
          <span class="text-z-sm">{{ t('settings.units.seconds') }}</span>
        </template>
      </ZInput>
    </ZFormItem>

    <ZFormItem
      :prop="`${scope}.durationSeconds`" :show-message="policy.durationSeconds !== null"
      :label="t('settings.errorProtection.cooldownTime')"
      :description="scope === 'sessionErrorProtection' ? t('settings.errorProtection.sessionCooldownHelp') : t('settings.errorProtection.cooldownHelp')"
    >
      <ZInput
        v-model="durationSeconds"
        :disabled="disabled || !policy.enabled"
        :aria-label="t('settings.errorProtection.cooldownTimeInSeconds')"
        type="number"
        v-bind="settingsLimits.errorProtection.durationSeconds"
        step="1"
      >
        <template #prefix>
          <Snowflake class="size-4" />
        </template>
        <template #suffix>
          <span class="text-z-sm">{{ t('settings.units.seconds') }}</span>
        </template>
      </ZInput>
    </ZFormItem>
    <slot />
  </div>
</template>
