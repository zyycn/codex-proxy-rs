<script setup lang="ts">
import type { PromptRewritePreviewResult, PromptRewriteRule } from '@/api'
import { ZButton, ZDialog, ZForm, ZFormItem, ZIconButton, ZInput, ZPopover, ZSegmented, ZTextarea } from '@codex-proxy/ui'
import { CircleAlert, Layers, LayoutGrid } from '@lucide/vue'
import { computed, ref, shallowRef, useId, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { previewPromptRewrite } from '@/api'
import ProviderSelect from '@/components/ProviderSelect.vue'
import { useRequestState } from '@/composables/useRequestState'
import { formatProviderLabel, isBuiltinProvider } from '@/providers/catalog'

const props = defineProps<{ rule?: PromptRewriteRule, disabled: boolean }>()
const emit = defineEmits<{ confirm: [rule: PromptRewriteRule] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const formId = useId()
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const draft = ref<PromptRewriteRule>({
  name: '',
  providers: [],
  matchMode: 'prefix',
  pattern: '',
  replacement: '',
})
const sample = ref('')
const testOpen = ref(false)
const preview = shallowRef<PromptRewritePreviewResult>()
const requestState = useRequestState()
const { loading } = requestState
const modes = computed(() => [
  {
    value: 'prefix',
    label: t('settings.promptRewrite.prefixMode'),
  },
  {
    value: 'regex',
    label: t('settings.promptRewrite.regexMode'),
  },
])
const patternLabel = computed(() => draft.value.matchMode === 'regex'
  ? t('settings.promptRewrite.regexPattern')
  : t('settings.promptRewrite.matchPrefix'))
const leadingOptions = computed(() => {
  const all = {
    value: '',
    label: t('common.providers.all'),
    icon: LayoutGrid,
  }
  const providers = draft.value.providers
  if (!providers.length || (providers.length === 1 && isBuiltinProvider(providers[0])))
    return all
  // 已保存的组合或自定义上游继续使用原范围
  return [
    all,
    {
      value: providers.join(', '),
      label: providers.map(provider => formatProviderLabel(provider)).join(' + '),
      icon: Layers,
    },
  ]
})

watch(open, (value) => {
  if (value) {
    draft.value = {
      name: props.rule?.name ?? '',
      providers: [
        ...(props.rule?.providers ?? []),
      ],
      matchMode: props.rule?.matchMode ?? 'prefix',
      pattern: props.rule?.pattern ?? '',
      replacement: props.rule?.replacement ?? '',
    }
    sample.value = ''
    testOpen.value = false
    formRef.value?.clearValidate()
  }
}, { immediate: true })

watch([
  draft,
  sample,
  open,
  () => props.disabled,
], () => {
  requestState.invalidate()
  preview.value = undefined
}, { deep: true, flush: 'sync' })

async function checkRule(showResult: boolean) {
  if (props.disabled || loading.value || !open.value)
    return false
  const id = requestState.start()
  try {
    if (!await formRef.value?.validate().catch(() => false) || !requestState.isCurrent(id))
      return false
    if (!showResult && (draft.value.matchMode === 'prefix' || preview.value))
      return true
    const result = await previewPromptRewrite({
      rule: draft.value,
      text: showResult ? sample.value : '',
    }, { signal: requestState.signal })
    if (!requestState.isCurrent(id))
      return false
    if (showResult)
      preview.value = result
    return true
  }
  catch { return false }
  finally { requestState.finish(id) }
}

async function confirm() {
  if (loading.value || !await checkRule(false))
    return
  emit('confirm', {
    ...draft.value,
    name: draft.value.name.trim(),
  })
  open.value = false
}
</script>

<template>
  <ZDialog v-model="open" destroy-on-close :title="rule ? t('settings.promptRewrite.editRule') : t('settings.promptRewrite.addRule')" width="52rem">
    <ZForm :id="formId" ref="formElement" :model="draft" novalidate @submit.stop.prevent="confirm">
      <ZFormItem :label="t('settings.promptRewrite.ruleName')" prop="name" :show-message="false" :rules="{ required: true, whitespace: true, message: t('settings.promptRewrite.nameRequired') }" required>
        <ZInput v-model="draft.name" :aria-label="t('settings.promptRewrite.ruleName')" :placeholder="t('settings.promptRewrite.namePlaceholder')" :disabled="disabled" />
      </ZFormItem>
      <ZFormItem :label="t('settings.promptRewrite.providers')">
        <ProviderSelect
          :model-value="draft.providers.join(', ')" :leading-option="leadingOptions"
          :aria-label="t('settings.promptRewrite.providers')" :disabled="disabled"
          @update:model-value="draft.providers = $event ? [$event] : []"
        />
      </ZFormItem>
      <ZFormItem :label="t('settings.promptRewrite.matchMode')">
        <template #label-extra>
          <ZPopover class="-my-1" :trigger="['hover', 'click']" placement="top-start">
            <template #reference="{ open: helpOpen }">
              <ZIconButton link :aria-label="t('settings.promptRewrite.matchHelp')" :aria-expanded="helpOpen" class="size-6!">
                <CircleAlert class="size-3.5" aria-hidden="true" />
              </ZIconButton>
            </template>
            <div class="max-h-[65dvh] max-w-80 space-y-3 overflow-y-auto overscroll-contain px-3 py-2 text-z-sm leading-relaxed text-z-text-secondary">
              <div class="space-y-2">
                <p class="font-medium text-z-text-primary">
                  {{ t('settings.promptRewrite.prefixMode') }}
                </p>
                <p>{{ t('settings.promptRewrite.prefixHelp') }}</p>
              </div>
              <div class="space-y-2">
                <p class="font-medium text-z-text-primary">
                  {{ t('settings.promptRewrite.regexMode') }}
                </p>
                <p>{{ t('settings.promptRewrite.regexHelp') }}</p>
                <p>{{ t('settings.promptRewrite.captureHelp') }}</p>
                <p>{{ t('settings.promptRewrite.regexLimits') }}</p>
              </div>
              <div class="space-y-2">
                <p>{{ t('settings.promptRewrite.replacementHelp') }}</p>
                <p>{{ t('settings.promptRewrite.testHelp') }}</p>
              </div>
            </div>
          </ZPopover>
        </template>
        <ZSegmented v-model="draft.matchMode" :options="modes" :aria-label="t('settings.promptRewrite.matchMode')" :disabled="disabled" />
      </ZFormItem>
      <div class="grid min-w-0 gap-4 sm:grid-cols-2">
        <ZFormItem :label="patternLabel" prop="pattern" :show-message="false" :rules="{ required: true, message: t('settings.promptRewrite.required') }" required>
          <ZTextarea v-model="draft.pattern" :aria-label="patternLabel" :disabled="disabled" :rows="4" resize="vertical" />
        </ZFormItem>
        <ZFormItem :label="t('settings.promptRewrite.replacement')">
          <ZTextarea v-model="draft.replacement" :aria-label="t('settings.promptRewrite.replacement')" :disabled="disabled" :rows="4" resize="vertical" />
        </ZFormItem>
      </div>
      <details :open="testOpen" class="text-z-sm text-z-text-secondary" @toggle="testOpen = ($event.target as HTMLDetailsElement).open">
        <summary class="cursor-pointer font-medium">
          {{ t('settings.promptRewrite.testRule') }}
        </summary>
        <div class="mt-4">
          <ZFormItem :label="t('settings.promptRewrite.sample')">
            <ZTextarea v-model="sample" :aria-label="t('settings.promptRewrite.sample')" :disabled="disabled" :rows="3" resize="vertical" />
          </ZFormItem>
          <ZFormItem v-if="preview" :label="t('settings.promptRewrite.result')">
            <template #label-extra>
              <span role="status" class="text-z-sm text-z-text-tertiary">
                {{ preview.matched ? t('settings.promptRewrite.matched') : t('settings.promptRewrite.unmatched') }}
              </span>
            </template>
            <ZTextarea :model-value="preview.output" :aria-label="t('settings.promptRewrite.result')" :rows="3" readonly resize="vertical" />
          </ZFormItem>
        </div>
      </details>
    </ZForm>
    <template #footer>
      <ZButton v-if="testOpen" class="mr-auto" :disabled="disabled || loading" @click="checkRule(true)">
        {{ t('settings.promptRewrite.test') }}
      </ZButton>
      <ZButton @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton native-type="submit" :form="formId" type="primary" :disabled="disabled || loading">
        {{ t('common.actions.confirm') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
