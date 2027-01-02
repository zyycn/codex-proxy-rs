<script setup lang="ts">
import { ZCard, ZFormItem, ZInput, ZInputTag, ZSwitch } from '@codex-proxy/ui'
import { Clock, MessageSquareText, Sparkles } from '@lucide/vue'
import { useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { notification as ZNotification } from '@/plugins/notification'
import { validWarmupPrompts } from '../utils/providerSettings'

defineProps<{
  provider: 'openai' | 'antigravity'
  disabled: boolean
}>()
const enabled = defineModel<boolean>('enabled', { required: true })
const cron = defineModel<string[]>('cron', { required: true })
const model = defineModel<string>('model')
const models = defineModel<string[]>('models')
const prompts = defineModel<string[]>('prompts', { required: true })
const promptInput = useTemplateRef<InstanceType<typeof ZInputTag>>('promptInput')
const { t } = useI18n({ useScope: 'global' })

function pastePrompts(event: ClipboardEvent) {
  const text = event.clipboardData?.getData('text/plain')
  if (!text || !/[\r\n]/.test(text))
    return
  event.preventDefault()
  const input = event.target
  if (!(input instanceof HTMLInputElement) || input.disabled || input.readOnly)
    return
  const lines = text.split(/[\r\n]+/).map(line => line.trim()).filter(Boolean)
  if (!lines.length)
    return
  const draft = input.value.trim()
  if (draft)
    lines.unshift(draft)
  const next = prompts.value.concat(lines)
  if (!validWarmupPrompts(next)) {
    ZNotification.warning({
      message: t('settings.form.invalidWarmupPrompts'),
    })
    return
  }
  if (draft)
    promptInput.value?.commit()
  prompts.value = next
}
</script>

<template>
  <ZCard class="@container" :description="t('settings.warmup.scheduleDescription')">
    <template #title>
      <span class="inline-flex items-center gap-1">
        {{ t('settings.warmup.title') }}
        <HelpPopover :label="t('settings.warmup.helpTitle')">
          <div class="space-y-2">
            <p>{{ t('settings.warmup.description') }}</p>
            <p>{{ provider === 'antigravity' ? t('settings.warmup.antigravityHelp') : t('settings.warmup.help') }}</p>
            <p>{{ t('settings.warmup.scheduleHelp') }}</p>
          </div>
        </HelpPopover>
      </span>
    </template>
    <template #actions>
      <ZSwitch
        v-model="enabled"
        class="min-h-z-control-sm"
        :disabled="disabled"
        :aria-label="t('settings.warmup.enableWarmup')"
        :active-text="t('common.values.on')"
        :inactive-text="t('common.values.off')"
        inline-prompt
        :width="56"
      />
    </template>
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-start @lg:grid-cols-3">
      <ZFormItem
        :show-message="enabled || cron.length > 0"
        :prop="provider === 'antigravity' ? 'providerSettings.antigravity.warmupCron' : 'accountWarmupCron'"
        :label="t('settings.warmup.cronExpression')"
        :description="t('settings.warmup.cronHelp')"
        :required="enabled"
      >
        <ZInputTag
          v-model="cron"
          collapse-tags
          collapse-tags-tooltip
          :disabled="disabled || !enabled"
          :aria-label="t('settings.warmup.cronExpression')"
          placeholder="0 8 * * *"
          maxlength="255"
          spellcheck="false"
        >
          <template #prefix>
            <Clock class="size-4" />
          </template>
        </ZInputTag>
      </ZFormItem>

      <ZFormItem
        v-if="provider === 'antigravity'"
        :show-message="enabled || Boolean(models?.length)"
        prop="providerSettings.antigravity.warmupModels"
        :label="t('settings.warmup.modelsLabel')"
        :description="t('settings.warmup.modelsHelp')"
        :required="enabled"
      >
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.warmup.modelsLabel') })" :content="t('settings.warmup.modelGroups')" />
        </template>
        <ZInputTag
          v-model="models"
          draggable
          collapse-tags
          collapse-tags-tooltip
          :max="16"
          :disabled="disabled || !enabled"
          :aria-label="t('settings.warmup.modelsLabel')"
          :placeholder="t('settings.warmup.modelPlaceholder')"
          spellcheck="false"
        >
          <template #prefix>
            <Sparkles class="size-4" />
          </template>
        </ZInputTag>
      </ZFormItem>
      <ZFormItem
        v-else
        :show-message="enabled || Boolean(model?.trim())"
        prop="accountWarmupModel"
        :label="t('settings.warmup.modelLabel')"
        :description="t('settings.warmup.modelHelp')"
        :required="enabled"
      >
        <ZInput
          v-model="model"
          :disabled="disabled || !enabled"
          :aria-label="t('settings.warmup.modelLabel')"
          :placeholder="t('settings.warmup.modelPlaceholder')"
        >
          <template #prefix>
            <Sparkles class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>

      <ZFormItem
        class="col-span-full @lg:col-span-1"
        :prop="`providerSettings.${provider}.warmupPrompts`"
        :label="t('settings.warmup.promptsLabel')"
        :description="t('settings.warmup.promptsHelp')"
      >
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.warmup.promptsLabel') })" :content="t('settings.warmup.promptLimits')" />
        </template>
        <ZInputTag
          ref="promptInput"
          v-model="prompts"
          collapse-tags
          collapse-tags-tooltip
          :max="16"
          :aria-label="t('settings.warmup.promptsLabel')"
          :placeholder="t('settings.warmup.promptsPlaceholder')"
          :disabled="disabled"
          @paste="pastePrompts"
        >
          <template #prefix>
            <MessageSquareText class="size-4" />
          </template>
        </ZInputTag>
      </ZFormItem>
    </div>
  </ZCard>
</template>
