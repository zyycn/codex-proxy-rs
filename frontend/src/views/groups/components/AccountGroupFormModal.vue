<script setup lang="ts">
import type { FormRules } from '@codex-proxy/ui'
import type { AccountGroupFormValue } from '../composables/useAccountGroups'

import type { AccountGroup } from '@/api'
import type { BuiltinProvider } from '@/providers/catalog'
import { normalizeRgbaHexColor, ZButton, ZCheckbox, ZColorPicker, ZDialog, ZEmpty, ZForm, ZFormItem, ZInput, ZSegmented, ZTextarea } from '@codex-proxy/ui'
import { computed, shallowRef, useTemplateRef } from 'vue'

import { useI18n } from 'vue-i18n'
import AccountModelAccessField from '@/components/account-model-access-field/index.vue'
import { accountModelAccessError } from '@/components/account-model-access-field/validation'
import HelpPopover from '@/components/HelpPopover.vue'
import ProviderSettingsSection from '@/components/ProviderSettingsSection.vue'
import { dialogBusyProps } from '@/utils/dialog'
import { ACCOUNT_GROUP_COLOR_PRESETS } from '../constants'

const props = defineProps<{
  group: AccountGroup | null
  saving: boolean
}>()

const emit = defineEmits<{
  save: []
}>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const form = defineModel<AccountGroupFormValue>('form', { required: true })
const provider = shallowRef<BuiltinProvider>('openai')
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const rules = computed<FormRules<AccountGroupFormValue>>(() => ({
  name: {
    required: true,
    whitespace: true,
    trigger: ['blur', 'change'],
    message: t('groups.actions.enterGroupName'),
  },
  modelAccess: {
    trigger: [],
    validator: () => {
      const error = accountModelAccessError(form.value.modelAccess)
      return error
        ? new Error(error)
        : true
    },
  },
  color: {
    validator: (_rule, value) => !!normalizeRgbaHexColor(value),
    trigger: 'change',
    message: t('groups.actions.selectValidGroupingColor'),
  },
}))
function initializeForm() {
  provider.value = 'openai'
  formRef.value?.clearValidate()
}

async function requestSave() {
  if (props.saving || !await formRef.value?.validate().catch(() => false))
    return
  emit('save')
}
const openAiPermissions = computed(() => [
  {
    key: 'allowImageGeneration',
    label: t('groups.editor.imageGeneration'),
    help: t('groups.editor.imageGenerationHelp'),
  },
  {
    key: 'allowSubagents',
    label: t('groups.editor.subagents'),
    help: t('groups.editor.subagentsHelp'),
  },
  {
    key: 'allowSound',
    label: t('groups.editor.sound'),
    help: t('groups.editor.soundHelp'),
  },
  {
    key: 'allowVideoUnderstanding',
    label: t('groups.editor.videoUnderstanding'),
    help: t('groups.editor.videoUnderstandingHelp'),
  },
  {
    key: 'allowLive',
    label: t('groups.editor.live'),
    help: t('groups.editor.liveHelp'),
  },
  {
    key: 'allowTranscription',
    label: t('groups.editor.transcription'),
    help: t('groups.editor.transcriptionHelp'),
  },
] as const)
const title = computed(() => props.group
  ? t('groups.actions.editGroup')
  : t('groups.filters.createGroup'))
const description = computed(() => props.group
  ? t('groups.editor.editDescription')
  : t('groups.editor.createDescription'))
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="title"
    :description="description"
    width="52rem"
    v-bind="dialogBusyProps(saving)"
    @open="initializeForm"
  >
    <ZForm ref="formElement" :model="form" :rules="rules" class="sm:grid-cols-[minmax(0,1fr)_fit-content(10rem)] sm:gap-x-6 md:grid-cols-[minmax(0,1fr)_fit-content(11rem)]" scroll-to-error focus-on-error novalidate @submit="requestSave">
      <ZFormItem prop="name" :show-message="false" :label="t('groups.editor.groupName')" required>
        <ZInput
          v-model="form.name"
          :aria-label="t('groups.editor.groupName')"
          :placeholder="t('groups.editor.forExampleProductionAccount')"
          :disabled="saving"
        />
      </ZFormItem>
      <ZFormItem prop="color" :show-message="Boolean(form.color.trim())" :label="t('groups.editor.groupColor')" required>
        <ZColorPicker
          v-model="form.color"
          class="sm:pl-0"
          :aria-label="t('groups.editor.selectGroupColor')"
          :predefine="ACCOUNT_GROUP_COLOR_PRESETS"
          show-alpha
          :disabled="saving"
        />
      </ZFormItem>
      <AccountModelAccessField
        class="col-span-full" :group-id="group?.id ?? null" :model-value="form.modelAccess" form-prop="modelAccess" :disabled="saving"
        @update:model-value="value => { if (value) form.modelAccess = value }"
      />
      <ZFormItem :label="t('groups.editor.description')" class="col-span-full">
        <ZTextarea
          v-model="form.description"
          :aria-label="t('groups.editor.groupDescription')"
          :rows="2"
          :placeholder="t('groups.editor.describePurposeOfThisGroup')"
          :disabled="saving"
        />
      </ZFormItem>
      <ProviderSettingsSection v-model="provider" class="col-span-full" :disabled="saving">
        <template v-if="provider === 'openai'">
          <ZFormItem :label="t('groups.editor.fastMode')">
            <template #label-extra>
              <HelpPopover :label="t('groups.editor.fastMode')" :content="t('groups.editor.fastModeHelp')" />
            </template>
            <ZSegmented
              v-model="form.fastMode"
              :aria-label="t('groups.editor.fastMode')"
              :options="[
                { label: t('common.values.default'), value: 'default' },
                { label: t('common.actions.disable'), value: 'disabled' },
                { label: t('groups.editor.forceFast'), value: 'enabled' },
                { label: t('groups.editor.forceUltrafast'), value: 'ultrafast' },
              ]"
              :disabled="saving"
            />
          </ZFormItem>
          <ZFormItem :label="t('groups.editor.allowedFeatures')">
            <template #label-extra>
              <HelpPopover wide :label="t('common.form.fieldHelp', { label: t('groups.editor.allowedFeatures') })">
                <p class="mb-2">
                  {{ t('groups.editor.allowedFeaturesHelp') }}
                </p>
                <dl class="m-0 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-2">
                  <template v-for="permission in openAiPermissions" :key="permission.key">
                    <dt class="font-emphasis text-z-text">
                      {{ permission.label }}
                    </dt>
                    <dd class="m-0">
                      {{ permission.help }}
                    </dd>
                  </template>
                </dl>
              </HelpPopover>
            </template>
            <div class="flex flex-wrap items-center gap-x-5 gap-y-3">
              <ZCheckbox
                v-for="permission in openAiPermissions"
                :key="permission.key"
                v-model="form.permissions[permission.key]"
                :label="permission.label"
                :disabled="saving"
              />
            </div>
          </ZFormItem>
        </template>
        <ZEmpty v-else :title="t('groups.editor.noProviderSettings')" size="small" surface="none" />
      </ProviderSettingsSection>
    </ZForm>

    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton
        type="primary"
        :loading="saving"
        @click="requestSave"
      >
        {{ t('groups.editor.saveGroup') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
