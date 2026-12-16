<script setup lang="ts">
import type { ProfileOptions, ProfilePreview, ProfileSelection } from './profile'
import type { ProfileChoice } from '@/api'
import type { ProfileEditorProps } from '@/components/request-profile/useProfileEditor'
import { ZFormItem, ZInput, ZSelect } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import ProfileEditorFrame from '@/components/request-profile/ProfileEditorFrame.vue'
import { useProfileEditor } from '@/components/request-profile/useProfileEditor'

const props = defineProps<ProfileEditorProps<ProfileSelection>>()
const model = defineModel<ProfileChoice<ProfileSelection> | null | undefined>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const { fieldSelection, preview, source, frame, fieldsDisabled } = useProfileEditor<ProfileSelection, ProfileOptions, ProfilePreview>(
  'xai',
  model,
  props,
  {
    defaultSelection: options => options.defaults,
    needsInput: selection => selection.versionMode === 'fixed' && !selection.clientVersion,
  },
)
const fields = computed(() => ([
  {
    key: 'clientIdentifier',
    label: t('settings.clientProfile.clientId'),
  },
  {
    key: 'clientMode',
    label: t('settings.clientProfile.operatingMode'),
  },
  {
    key: 'targetOs',
    label: t('settings.clientProfile.operatingSystem'),
  },
  {
    key: 'targetArch',
    label: t('settings.clientProfile.cpuArchitecture'),
  },
] as const))

const versionMode = computed({
  get: () => fieldSelection.value?.versionMode ?? 'latest',
  set: (value: string) => {
    if (fieldSelection.value) {
      model.value = {
        ...fieldSelection.value,
        versionMode: value === 'fixed'
          ? 'fixed'
          : 'latest',
        clientVersion: value === 'fixed'
          ? preview.value?.clientVersion ?? null
          : null,
      }
    }
  },
})

function updateField(key: keyof ProfileSelection, value: string) {
  if (fieldSelection.value) {
    model.value = {
      ...fieldSelection.value,
      [key]: key === 'clientVersion'
        ? value || null
        : value,
    }
  }
}
</script>

<template>
  <ProfileEditorFrame v-model="source" v-bind="frame" :source-label="t('settings.clientProfile.xaiClientIdentitySource')">
    <template #source-extra>
      <slot name="source-extra" />
    </template>
    <div class="grid gap-4 sm:grid-cols-2">
      <ZFormItem :label="t('settings.clientProfile.clientType')">
        <ZInput model-value="Grok CLI" readonly :disabled="fieldsDisabled" />
      </ZFormItem>
      <ZFormItem :label="t('settings.clientProfile.versionStrategy')">
        <ZSelect v-model="versionMode" class="w-full" :disabled="fieldsDisabled" :options="[{ label: t('settings.clientProfile.followLatestVersion'), value: 'latest' }, { label: t('settings.clientProfile.customVersion'), value: 'fixed' }]" />
      </ZFormItem>
    </div>
    <div v-if="fieldSelection?.versionMode === 'fixed'" class="grid gap-4 sm:grid-cols-2">
      <ZFormItem :label="t('settings.clientProfile.grokCliVersion')" :required="!fieldsDisabled">
        <ZInput :model-value="fieldSelection?.clientVersion ?? ''" :disabled="fieldsDisabled" :placeholder="t('settings.clientProfile.forExample')" @update:model-value="updateField('clientVersion', $event)" />
      </ZFormItem>
      <ZFormItem v-for="field in fields" :key="field.key" :label="field.label" :required="!fieldsDisabled">
        <ZInput :model-value="fieldSelection?.[field.key]" :disabled="fieldsDisabled" @update:model-value="updateField(field.key, $event)" />
      </ZFormItem>
    </div>
  </ProfileEditorFrame>
</template>
