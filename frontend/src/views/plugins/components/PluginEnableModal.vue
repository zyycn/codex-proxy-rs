<script setup lang="ts">
import type { JsonSchema } from '../utils/model'

import type { ConfigurePluginInstanceRequest, PluginArtifactMetadata, PluginInstance } from '@/api'
import { ZButton, ZDialog, ZTag } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { dialogBusyProps } from '@/utils/dialog'
import PluginConfigurationSummary from './PluginConfigurationSummary.vue'
import PluginHelpPopover from './PluginHelpPopover.vue'

const props = defineProps<{
  request?: ConfigurePluginInstanceRequest
  metadata?: PluginArtifactMetadata
  replacements: (Pick<PluginInstance, 'id' | 'name'> & { version?: string })[]
  compatibilityWarning?: string | null
  saving: boolean
}>()

defineEmits<{ confirm: [], closed: [] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const parameters = computed(() => {
  const schema = props.metadata?.configurationSchema as JsonSchema | undefined
  return Object.entries(props.request?.configuration ?? {})
    .filter(([key]) => !props.metadata?.secretFields.includes(key))
    .map(([key, value]) => ({
      key,
      label: schema?.properties?.[key]?.title ?? key,
      value: value == null
        ? t('plugins.enable.notSet')
        : typeof value === 'string'
          ? value
          : JSON.stringify(value),
    }))
})
</script>

<template>
  <ZDialog v-model="open" :title="replacements.length ? t('plugins.enable.switchActiveConfiguration') : t('plugins.enable.enablePluginConfiguration')" :type="compatibilityWarning ? 'warning' : 'default'" width="36rem" v-bind="dialogBusyProps(saving)" @closed="$emit('closed')">
    <div v-if="request" class="grid gap-4">
      <div v-if="compatibilityWarning" role="alert" class="grid gap-2 rounded-z bg-z-fill-alter p-4 text-z-sm">
        <p class="m-0 font-emphasis text-z-warning">
          {{ t('plugins.enable.incompatibleRisk') }}
        </p>
        <p class="m-0 wrap-anywhere text-z-text-secondary">
          {{ compatibilityWarning }}
        </p>
        <p class="m-0 text-z-text-secondary">
          {{ t('plugins.enable.confirmationScope') }}
        </p>
      </div>
      <div class="grid gap-3 rounded-z bg-z-fill-alter p-4">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <strong class="min-w-0 flex-1 wrap-anywhere text-z-sm">{{ request.name }}</strong>
          <ZTag v-if="metadata">
            {{ metadata.version }}
          </ZTag>
          <ZTag type="primary">
            {{ t('plugins.enable.willBeEnabled') }}
          </ZTag>
        </div>
        <dl v-if="parameters.length" class="m-0 grid grid-cols-1 gap-3 text-z-sm sm:grid-cols-2">
          <div v-for="parameter in parameters" :key="parameter.key" class="grid min-w-0 gap-1">
            <dt class="wrap-anywhere text-z-text-secondary">
              {{ parameter.label }}
            </dt>
            <dd class="m-0 max-h-24 overflow-y-auto whitespace-pre-wrap wrap-anywhere">
              {{ parameter.value }}
            </dd>
          </div>
        </dl>
        <PluginConfigurationSummary :instance="request" :metadata="metadata" :show-command="false" />
      </div>
      <div v-if="replacements.length" class="grid gap-2">
        <div class="flex items-center gap-1.5 text-z-xs text-z-text-secondary">
          <span>{{ t('plugins.enable.configurationsToDisable', { count: replacements.length }) }}</span>
          <PluginHelpPopover :label="t('plugins.enable.toggleEnablementInstructions')">
            {{ t('plugins.enable.disableDescription') }}
          </PluginHelpPopover>
        </div>
        <ul class="m-0 max-h-40 list-none space-y-2 overflow-y-auto p-0">
          <li v-for="instance in replacements" :key="instance.id" class="flex items-center gap-3 rounded-z bg-z-fill-alter p-3">
            <span class="min-w-0 flex-1 wrap-anywhere text-z-sm font-emphasis">{{ instance.name }}</span>
            <div class="flex shrink-0 flex-wrap items-center justify-end gap-2">
              <ZTag v-if="instance.version">
                {{ instance.version }}
              </ZTag>
              <ZTag type="warning">
                {{ t('plugins.enable.willBeDeactivated') }}
              </ZTag>
            </div>
          </li>
        </ul>
      </div>
    </div>
    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :loading="saving" :disabled="!request" @click="$emit('confirm')">
        {{ compatibilityWarning ? t('plugins.enable.continueStartup') : replacements.length ? t('plugins.enable.confirmSwitch') : t('plugins.enable.confirmEnable') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
