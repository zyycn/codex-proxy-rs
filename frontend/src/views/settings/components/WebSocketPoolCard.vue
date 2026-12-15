<script setup lang="ts">
import { ZCard, ZFormItem, ZInput, ZSwitch } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

interface WebSocketPoolFormValue {
  maxAgeMs: number | null
  maxConnecting: number | null
  fastPathBudgetMs: number | null
  idleTimeoutMs: number | null
  streamIdleTimeoutMs: number | null
  chatCompletionsIncrementalEnabled: boolean
  chatCompletionsIncrementalMinBytes: number | null
}

type NumericFieldKey = Exclude<keyof WebSocketPoolFormValue, 'chatCompletionsIncrementalEnabled'>

defineProps<{ disabled: boolean }>()
const settings = defineModel<WebSocketPoolFormValue>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const fields = computed(() => [
  {
    key: 'maxAgeMs' as const,
    label: t('settings.websocketPool.maxAgeMs'),
    help: t('settings.websocketPool.maxAgeMsHelp'),
  },
  {
    key: 'maxConnecting' as const,
    label: t('settings.websocketPool.maxConnecting'),
    help: t('settings.websocketPool.maxConnectingHelp'),
  },
  {
    key: 'fastPathBudgetMs' as const,
    label: t('settings.websocketPool.fastPathBudgetMs'),
    help: t('settings.websocketPool.fastPathBudgetMsHelp'),
  },
  {
    key: 'idleTimeoutMs' as const,
    label: t('settings.websocketPool.idleTimeoutMs'),
    help: t('settings.websocketPool.idleTimeoutMsHelp'),
  },
  {
    key: 'streamIdleTimeoutMs' as const,
    label: t('settings.websocketPool.streamIdleTimeoutMs'),
    help: t('settings.websocketPool.streamIdleTimeoutMsHelp'),
  },
])

function update(key: NumericFieldKey, value: string) {
  const number = value.trim()
    ? Number(value)
    : Number.NaN
  settings.value = {
    ...settings.value,
    [key]: Number.isFinite(number)
      ? number
      : null,
  }
}

function updateEnabled(value: boolean) {
  settings.value = {
    ...settings.value,
    chatCompletionsIncrementalEnabled: value,
  }
}
</script>

<template>
  <ZCard class="@container" :header="t('settings.websocketPool.title')" :description="t('settings.websocketPool.description')">
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @4xl:grid-cols-5">
      <ZFormItem v-for="field in fields" :key="field.key" :prop="`openaiWebsocketPool.${field.key}`" :label="field.label">
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: field.label })">
            <p class="whitespace-pre-line">
              {{ field.help }}
            </p>
          </HelpPopover>
        </template>
        <ZInput :model-value="String(settings[field.key] ?? '')" :aria-label="field.key === 'maxConnecting' ? field.label : t('settings.units.withUnit', { label: field.label, unit: t('settings.units.milliseconds') })" type="number" v-bind="settingsLimits.openaiWebsocketPool[field.key]" step="1" :disabled="disabled" @update:model-value="update(field.key, $event)">
          <template v-if="field.key !== 'maxConnecting'" #suffix>
            {{ t('settings.units.milliseconds') }}
          </template>
        </ZInput>
      </ZFormItem>
    </div>

    <div class="mt-5 grid min-w-0 gap-4.5 border-t border-border/60 pt-4.5 @md:grid-cols-2">
      <ZFormItem prop="openaiWebsocketPool.chatCompletionsIncrementalEnabled" :label="t('settings.websocketPool.chatCompletionsIncrementalEnabled')">
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.websocketPool.chatCompletionsIncrementalEnabled') })">
            <p class="whitespace-pre-line">
              {{ t('settings.websocketPool.chatCompletionsIncrementalEnabledHelp') }}
            </p>
          </HelpPopover>
        </template>
        <ZSwitch
          :model-value="settings.chatCompletionsIncrementalEnabled"
          :aria-label="t('settings.websocketPool.chatCompletionsIncrementalEnabled')"
          :active-text="t('common.values.on')"
          :inactive-text="t('common.values.off')"
          inline-prompt
          :width="56"
          :disabled="disabled"
          @update:model-value="updateEnabled(Boolean($event))"
        />
      </ZFormItem>

      <ZFormItem prop="openaiWebsocketPool.chatCompletionsIncrementalMinBytes" :label="t('settings.websocketPool.chatCompletionsIncrementalMinBytes')">
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.websocketPool.chatCompletionsIncrementalMinBytes') })">
            <p class="whitespace-pre-line">
              {{ t('settings.websocketPool.chatCompletionsIncrementalMinBytesHelp') }}
            </p>
          </HelpPopover>
        </template>
        <ZInput
          :model-value="String(settings.chatCompletionsIncrementalMinBytes ?? '')"
          :aria-label="t('settings.websocketPool.chatCompletionsIncrementalMinBytes')"
          type="number"
          v-bind="settingsLimits.openaiWebsocketPool.chatCompletionsIncrementalMinBytes"
          step="1024"
          :disabled="disabled || !settings.chatCompletionsIncrementalEnabled"
          @update:model-value="update('chatCompletionsIncrementalMinBytes', $event)"
        >
          <template #suffix>
            B
          </template>
        </ZInput>
      </ZFormItem>
    </div>
  </ZCard>
</template>
