<script setup lang="ts">
import type { FormRule } from '@codex-proxy/ui'
import type { QuotaResetConfig, ResetWindowWeights } from '@/api'
import { ZButton, ZDialog, ZForm, ZFormItem, ZInput } from '@codex-proxy/ui'
import { computed, ref, shallowRef, useId, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'
import ResetWindowWeightsFields from './ResetWindowWeightsFields.vue'

const props = defineProps<{
  config: QuotaResetConfig
  defaults: QuotaResetConfig
}>()
const emit = defineEmits<{ confirm: [config: QuotaResetConfig] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const formId = useId()
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const draft = ref({ fiveHour: '', weekly: '', monthly: '' })
const submitted = shallowRef(false)
const toleranceMinutes = ref('0')
const multipleWindows = computed(() => Object.values(draft.value).filter(value => Number(value) > 0).length > 1)
const toleranceRule = computed<FormRule>(() => ({
  type: 'integer',
  required: true,
  ...settingsLimits.quotaResetToleranceMinutes,
  transform: value => value.trim() === ''
    ? undefined
    : Number(value),
  message: t('settings.resetPriority.invalidTolerance'),
}))

function replaceDraft(config: QuotaResetConfig) {
  for (const key of Object.keys(draft.value) as (keyof ResetWindowWeights)[])
    draft.value[key] = String(config[key])
  toleranceMinutes.value = String(config.toleranceMinutes)
  submitted.value = false
  formRef.value?.clearValidate()
}

watch(open, (value) => {
  if (value)
    replaceDraft(props.config)
}, { immediate: true })

async function confirm() {
  submitted.value = true
  if (!await formRef.value?.validate().catch(() => false))
    return
  emit('confirm', {
    fiveHour: Number(draft.value.fiveHour),
    weekly: Number(draft.value.weekly),
    monthly: Number(draft.value.monthly),
    toleranceMinutes: Number(toleranceMinutes.value),
  })
  open.value = false
}
</script>

<template>
  <ZDialog v-model="open" destroy-on-close :title="t('settings.rotation.quotaResetPrioritySettings')" :description="t('settings.resetPriority.description')" width="36rem">
    <ZForm :id="formId" ref="formElement" class="gap-5" :model="{ resetWindowWeights: draft, toleranceMinutes }" novalidate @submit="confirm">
      <ResetWindowWeightsFields v-model="draft" :submitted="submitted" :help="t('settings.resetPriority.windowHelp')" />
      <ZFormItem
        prop="toleranceMinutes"
        :label="t('settings.resetPriority.tolerance')"
        :description="multipleWindows ? t('settings.resetPriority.multipleWindows') : undefined"
        :rules="toleranceRule"
      >
        <template #label-extra>
          <HelpPopover
            icon="question"
            placement="top"
            :label="t('common.form.fieldHelp', { label: t('settings.resetPriority.tolerance') })"
            :content="t('settings.resetPriority.toleranceHelp')"
          />
        </template>
        <ZInput v-model="toleranceMinutes" type="number" v-bind="settingsLimits.quotaResetToleranceMinutes" step="1" :aria-label="t('settings.resetPriority.tolerance')" :validate-event="submitted">
          <template #suffix>
            {{ t('settings.units.minutes') }}
          </template>
        </ZInput>
      </ZFormItem>
    </ZForm>
    <template #footer>
      <ZButton class="mr-auto" @click="replaceDraft(defaults)">
        {{ t('common.actions.reset') }}
      </ZButton>
      <ZButton @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton native-type="submit" :form="formId" type="primary">
        {{ t('common.actions.confirm') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
