<script setup lang="ts">
import type { ConfigurePluginInstanceRequest, PluginArtifact, PluginInstance, PluginVersionPlan } from '@/api'

import { ZButton, ZDialog, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'
import { Blocks, Settings2, ShieldCheck } from '@lucide/vue'
import { cloneDeep } from 'es-toolkit'
import { computed, nextTick, ref, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { dialogBusyProps } from '@/utils/dialog'
import { hasPluginParameters } from '../utils/catalog'
import { hasInvalidFailurePolicy, pluginRequestBindingEntries } from '../utils/model'
import PluginBindingEditor from './PluginBindingEditor.vue'
import PluginConfigurationFields from './PluginConfigurationFields.vue'
import PluginFrontendAuthenticationEditor from './PluginFrontendAuthenticationEditor.vue'
import PluginHelpPopover from './PluginHelpPopover.vue'

const props = defineProps<{
  instance: PluginInstance | null
  artifact: PluginArtifact | null
  draft: PluginVersionPlan | null
  error: string
  saving: boolean
}>()

const emit = defineEmits<{ save: [value: ConfigurePluginInstanceRequest] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const name = shallowRef('')
const section = shallowRef('general')
const configurationValid = shallowRef(true)
const authenticationValid = shallowRef(true)
const bindingsValid = shallowRef(true)
const secretValues = ref<Record<string, string | null>>({})
const configuration = ref<Record<string, unknown>>({})
const bindings = ref<ConfigurePluginInstanceRequest['bindings']>([])
const configurationFields = useTemplateRef<{ focusInvalid: () => Promise<unknown>, validationMessage: string }>('configurationFields')
const bindingEditor = useTemplateRef<{ focusInvalid: () => string | undefined }>('bindingEditor')
const authenticationEditor = useTemplateRef<{ validationError: string }>('authenticationEditor')
const existingSecretFields = computed(() => props.draft?.secretFields ?? props.instance?.secretFields ?? [])
const versionChanged = computed(() => Boolean(props.instance && props.artifact && props.instance.artifactSha256 !== props.artifact.metadata.sha256))
const authenticationContribution = computed(() => props.artifact && props.artifact.metadata.contributes.frontend_authentication)
const authenticationBinding = computed({
  get: () => bindings.value.find(binding => binding.contribution === authenticationContribution.value?.id) ?? null,
  set: (binding) => {
    const others = bindings.value.filter(value => value.contribution !== authenticationContribution.value?.id)
    bindings.value = binding
      ? [
          ...others,
          cloneDeep(binding),
        ]
      : others
  },
})
const requestEntries = computed(() => props.artifact
  ? pluginRequestBindingEntries(props.artifact.metadata)
  : [])
const hasRequestBindings = computed(() => requestEntries.value.length > 0)
const helpItems = computed(() => {
  const rows = requestEntries.value
  const items: { label: string, detail: string }[] = []
  if (rows.some(row => row.capability === 'observer')) {
    items.push({
      label: t('plugins.fields.eventObservation'),
      detail: t('plugins.bindings.observationHelp'),
    })
  }
  if (rows.some(row => row.scope !== 'none')) {
    items.push({
      label: t('plugins.configuration.customScope'),
      detail: t('plugins.bindings.scopeHelp'),
    })
  }
  if (rows.some(row => row.hasOrder)) {
    items.push({
      label: t('plugins.bindings.executionOrder'),
      detail: t('plugins.bindings.priorityHelp'),
    })
  }
  return items
})
const hasParameters = computed(() => !props.instance || Boolean(props.artifact && hasPluginParameters(props.artifact))
  || existingSecretFields.value.length > 0
  || Object.keys(configuration.value).length > 0)
const onlyBindings = computed(() => hasRequestBindings.value && !authenticationContribution.value
  && !props.instance?.configurationRequired && !hasParameters.value)
const sections = computed(() => [
  {
    label: t('plugins.configuration.pluginParameters'),
    value: 'general',
    icon: Settings2,
  },
  ...(hasRequestBindings.value
    ? [
        {
          label: t('plugins.configuration.advancedSettings'),
          value: 'requests',
          icon: Blocks,
        },
      ]
    : []),
  ...(authenticationContribution.value
    ? [
        {
          label: t('plugins.configuration.clientAuthentication'),
          value: 'authentication',
          icon: ShieldCheck,
        },
      ]
    : []),
])
const title = computed(() => {
  if (!props.instance)
    return t('plugins.instances.add')
  return versionChanged.value
    ? t('plugins.configuration.switchTo', { version: props.artifact?.metadata.version })
    : t('plugins.configuration.pluginSettings')
})
const primaryLabel = computed(() => {
  if (!props.instance)
    return t('plugins.instances.createDisabled')
  if (versionChanged.value)
    return t('plugins.configuration.applyAndSwitch')
  return props.instance.configurationRequired
    ? t('plugins.configuration.saveAndEnable')
    : t('plugins.configuration.saveSettings')
})

async function focusConfigurationInvalid() {
  section.value = 'general'
  await nextTick()
  await configurationFields.value?.focusInvalid()
}

async function submit() {
  const instance = props.instance
  const artifact = props.artifact
  if (!artifact || !name.value.trim())
    return
  if (!configurationValid.value) {
    ZNotification.warning({ message: configurationFields.value?.validationMessage || t('plugins.configuration.checkPluginParameters') })
    await focusConfigurationInvalid()
    return
  }
  if (!bindingsValid.value) {
    section.value = 'requests'
    await nextTick()
    const message = bindingEditor.value?.focusInvalid()
    if (message)
      ZNotification.warning({ message })
    return
  }
  if (!authenticationValid.value) {
    section.value = 'authentication'
    ZNotification.warning({ message: authenticationEditor.value?.validationError || t('plugins.configuration.invalidIdentityMappings') })
    return
  }
  const input: ConfigurePluginInstanceRequest = {
    name: name.value.trim(),
    artifactSha256: artifact.metadata.sha256,
    enabled: Boolean(instance && (instance.enabled || (!versionChanged.value && instance.configurationRequired))),
    configuration: cloneDeep(configuration.value),
    bindings: cloneDeep(bindings.value),
  }
  if (Object.keys(secretValues.value).length)
    input.secrets = cloneDeep(secretValues.value)
  emit('save', input)
}

watch(open, async (value) => {
  if (!value)
    return
  name.value = props.instance?.name ?? ''
  secretValues.value = {}
  configuration.value = cloneDeep(props.draft?.configuration ?? props.instance?.configuration ?? props.artifact?.configurationDefaults ?? {})
  bindings.value = cloneDeep(props.draft?.bindings ?? props.instance?.bindings ?? [])
  configurationValid.value = true
  authenticationValid.value = true
  bindingsValid.value = true
  const invalidPolicy = bindings.value.find(hasInvalidFailurePolicy)
  section.value = hasRequestBindings.value && (!hasParameters.value || invalidPolicy)
    ? 'requests'
    : 'general'
  if (authenticationContribution.value && invalidPolicy?.stage === 'authentication')
    section.value = 'authentication'
  if (props.instance?.configurationRequired && !invalidPolicy)
    await focusConfigurationInvalid()
}, { immediate: true })

function clearSecrets() {
  secretValues.value = {}
}
</script>

<template>
  <ZDialog v-model="open" destroy-on-close :title="title" :description="artifact ? `${instance?.name ?? artifact.metadata.displayName} · ${artifact.metadata.version}` : undefined" :width="onlyBindings ? '42rem' : '48rem'" v-bind="dialogBusyProps(saving)" @closed="clearSecrets">
    <div v-if="artifact" class="grid gap-5">
      <div v-if="error" role="alert" class="grid gap-1 text-z-sm text-z-warning-text">
        <span>{{ error }}</span>
        <span class="text-z-xs text-z-text-secondary">{{ t('plugins.configuration.unchangedVersion') }}</span>
      </div>
      <ZSegmented v-if="!onlyBindings && sections.length > 1" v-model="section" :options="sections" :aria-label="t('plugins.configuration.pluginSettingsPartition')" :disabled="saving" class="w-fit max-w-full" />
      <div v-show="section === 'general'" class="grid gap-5">
        <ZFormItem v-if="!instance" :label="t('plugins.instances.name')" required>
          <ZInput v-model="name" :aria-label="t('plugins.instances.name')" :disabled="saving" />
        </ZFormItem>
        <PluginConfigurationFields
          ref="configurationFields"
          v-model:configuration="configuration"
          v-model:secrets="secretValues"
          :schema="artifact.metadata.configurationSchema"
          :secret-fields="artifact.metadata.secretFields"
          :existing-secret-fields="existingSecretFields"
          :disabled="saving"
          @validity-change="configurationValid = $event"
        />
      </div>
      <PluginBindingEditor
        v-if="hasRequestBindings"
        v-show="section === 'requests'"
        ref="bindingEditor"
        :key="`${instance?.id}:${artifact.metadata.sha256}`"
        v-model="bindings"
        :metadata="artifact.metadata"
        :active="open && section === 'requests'"
        :disabled="saving"
        @validity-change="bindingsValid = $event"
      />
      <PluginFrontendAuthenticationEditor
        v-if="authenticationContribution"
        v-show="section === 'authentication'"
        ref="authenticationEditor"
        v-model="authenticationBinding"
        :contribution="authenticationContribution"
        :active="open && section === 'authentication'"
        :disabled="saving"
        @validity-change="authenticationValid = $event"
      />
    </div>
    <template #footer>
      <PluginHelpPopover v-if="section === 'requests' && helpItems.length" :label="t('plugins.bindings.settingsHelp')" show-label class="mr-auto">
        <dl class="m-0 grid gap-3">
          <div v-for="item in helpItems" :key="item.label" class="grid gap-0.5">
            <dt class="font-emphasis text-z-text">
              {{ item.label }}
            </dt>
            <dd class="m-0">
              {{ item.detail }}
            </dd>
          </div>
        </dl>
      </PluginHelpPopover>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :loading="saving" :disabled="!name.trim() || !artifact" @click="submit">
        {{ primaryLabel }}
      </ZButton>
    </template>
  </ZDialog>
</template>
