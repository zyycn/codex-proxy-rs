<script setup lang="ts">
import type { PluginArtifactMetadata, PluginCapabilityBinding } from '@/api'

import { ZFormItem, ZInputNumber, ZSelect, ZSwitch } from '@codex-proxy/ui'
import { computed, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useAccountGroupCatalog } from '@/composables/useAccountGroupCatalog'
import { useApiKeyCatalog } from '@/composables/useApiKeyCatalog'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'
import { usePluginBindingDrafts } from '../composables/usePluginBindingDrafts'
import { pluginCapabilityLabel } from '../utils/model'
import PluginPlatformPicker from './PluginPlatformPicker.vue'
import PluginResourcePicker from './PluginResourcePicker.vue'
import PluginScopeInput from './PluginScopeInput.vue'

const props = withDefaults(defineProps<{ metadata: PluginArtifactMetadata, disabled?: boolean, active?: boolean }>(), { active: true })

const emit = defineEmits<{ validityChange: [valid: boolean] }>()

const { t } = useI18n({ useScope: 'global' })

const bindings = defineModel<PluginCapabilityBinding[]>({ required: true })
const { entries, patch, toggle, setGlobal } = usePluginBindingDrafts(bindings, () => props.metadata)

// 同一弹窗的多个绑定共享选项，分组和密钥查询可能返回相同的错误
function onResourceError(error: unknown) {
  ZNotification.error({
    message: errorMessage(error),
    deduplicate: true,
  })
}

const keyCatalog = useApiKeyCatalog(onResourceError)
const groupCatalog = useAccountGroupCatalog({ immediate: false, onError: onResourceError })
const keyOptions = computed(() => keyCatalog.keys.value.map(item => ({
  id: item.id,
  label: `${item.name} · ${item.prefix}`,
  disabled: !item.enabled,
})))
const groupOptions = computed(() => groupCatalog.groups.value.map(item => ({
  id: item.id,
  label: item.name,
  disabled: !item.enabled,
})))

watch(() => props.active && entries.value.some(entry => entry.binding && entry.custom), (active) => {
  if (active) {
    void keyCatalog.loadKeys()
    void groupCatalog.loadGroups()
  }
  else {
    keyCatalog.invalidate()
    groupCatalog.invalidate()
  }
}, { immediate: true })

type BindingEntry = typeof entries.value[number]
const invalidEntry = computed(() => entries.value.find(entry => entry.missingScope || entry.invalidPolicy))
watch(invalidEntry, entry => emit('validityChange', !entry), { immediate: true })

const groups = computed(() => {
  const map = new Map<string, typeof entries.value>()
  for (const entry of entries.value) {
    if (!map.has(entry.capability))
      map.set(entry.capability, [])
    map.get(entry.capability)!.push(entry)
  }
  return Array.from(map, ([capability, items]) => ({ capability, items }))
})

const scopeOptions = computed(() => [
  {
    value: 'all',
    label: t('plugins.configuration.allRequests'),
  },
  {
    value: 'custom',
    label: t('plugins.configuration.customScope'),
  },
])
const failureLabels = computed(() => ({
  reject: t('plugins.bindings.rejectRequest'),
  delegate: t('plugins.bindings.continueToNextHandler'),
  observe: t('plugins.bindings.recordFailure'),
}))

function fixedPolicyLabel(entry: BindingEntry) {
  return entry.stage === 'retry'
    ? t('plugins.bindings.stopRetrying')
    : failureLabels.value[entry.fixedFailurePolicy]
}

function failureOptions(entry: BindingEntry) {
  const fixed = {
    label: fixedPolicyLabel(entry),
    value: entry.fixedFailurePolicy,
  }
  // 不合规的已保存值仅供对照，必须由用户明确选择新策略。
  if (!entry.invalidPolicy || !entry.binding)
    return [fixed]
  const current = entry.binding.failurePolicy
  return [
    { label: failureLabels.value[current], value: current, disabled: true },
    fixed,
  ]
}

function policyError(entry: BindingEntry) {
  return t('plugins.bindings.unsupportedPolicy', {
    name: entry.label,
    policy: fixedPolicyLabel(entry),
  })
}

const selectors = new Map<string, { focus: () => void }>()

function setSelector(key: string, selector: unknown) {
  if (selector)
    selectors.set(key, selector as { focus: () => void })
  else
    selectors.delete(key)
}

function focusInvalid() {
  const entry = invalidEntry.value
  if (!entry)
    return
  selectors.get(entry.missingScope
    ? entry.key
    : `policy:${entry.key}`)?.focus()
  return entry.missingScope
    ? t('plugins.bindings.missingScope', { name: entry.label })
    : policyError(entry)
}
defineExpose({ focusInvalid })
</script>

<template>
  <div class="grid gap-5">
    <section v-for="group in groups" :key="group.capability" class="grid min-w-0 gap-2" :aria-label="pluginCapabilityLabel(group.capability)">
      <h3 class="m-0 text-z-sm font-emphasis text-z-text-secondary">
        {{ pluginCapabilityLabel(group.capability) }}
      </h3>
      <div class="grid min-w-0 gap-3 rounded-z-lg bg-z-fill-alter px-2.5 py-3 sm:p-4">
        <article v-for="entry in group.items" :key="entry.key" class="grid min-w-0 gap-3">
          <ZFormItem
            :for="`setting-${entry.key}`"
            label-position="left"
            label-width="max-content"
            size="small"
            class="grid-cols-[minmax(0,1fr)_auto]! items-center! gap-x-2! sm:gap-x-4!"
          >
            <template #label>
              <span class="grid min-w-0 cursor-pointer gap-0.5 text-balance wrap-break-word text-z-sm font-medium text-z-text sm:text-z">
                {{ entry.label }}
                <span v-if="entry.binding && entry.scope === 'none'" class="text-z-xs font-normal wrap-anywhere text-z-text-secondary">
                  {{ entry.scopeLabel }}
                </span>
              </span>
            </template>
            <div class="flex min-h-z-control-sm items-center justify-end gap-1.5 sm:gap-4">
              <ZSelect
                v-if="entry.binding && entry.scope !== 'none'"
                :ref="el => setSelector(entry.key, el)"
                :model-value="entry.custom ? 'custom' : 'all'"
                :aria-label="t('plugins.bindings.requestScope', { name: entry.label })"
                :options="scopeOptions"
                size="small"
                class="w-27 sm:w-30 [&:lang(en)]:w-36"
                :disabled="disabled"
                @update:model-value="setGlobal(entry, $event === 'all')"
              />
              <ZSwitch
                :id="`setting-${entry.key}`"
                size="default"
                :model-value="Boolean(entry.binding)"
                :aria-label="`${pluginCapabilityLabel(entry.capability)} · ${entry.label}`"
                :active-text="t('common.values.on')" :inactive-text="t('common.values.off')"
                inline-prompt :width="56" :disabled="disabled"
                @update:model-value="toggle(entry, $event)"
              />
            </div>
          </ZFormItem>
          <template v-if="entry.binding">
            <div v-if="entry.custom" class="request-filters grid min-w-0 grid-cols-1 gap-4" :class="entry.scope === 'provider' ? 'sm:grid-cols-3' : 'sm:grid-cols-2'">
              <ZFormItem :label="t('plugins.bindings.clientKey')">
                <PluginResourcePicker
                  :model-value="entry.binding.clientKeyIds"
                  kind="keys"
                  :options="keyOptions"
                  :loading="keyCatalog.loading.value"
                  :error="keyCatalog.error.value"
                  :disabled="disabled"
                  @update:model-value="patch(entry.key, { clientKeyIds: $event })"
                />
              </ZFormItem>
              <ZFormItem :label="t('plugins.bindings.accountGrouping')">
                <PluginResourcePicker
                  :model-value="entry.binding.accountGroupIds"
                  kind="groups"
                  :options="groupOptions"
                  :loading="groupCatalog.loading.value"
                  :error="groupCatalog.error.value"
                  :disabled="disabled"
                  @update:model-value="patch(entry.key, { accountGroupIds: $event })"
                />
              </ZFormItem>
              <ZFormItem v-if="entry.scope === 'provider'" :label="t('plugins.bindings.providerScope')">
                <PluginPlatformPicker
                  :model-value="entry.binding.providerIds"
                  :adapter="entry.stage === 'upstream'"
                  :disabled="disabled"
                  @update:model-value="patch(entry.key, { providerIds: $event })"
                />
              </ZFormItem>
              <PluginScopeInput :model-value="entry.binding.models" :label="t('plugins.bindings.modelScope')" :placeholder="t('plugins.bindings.oneModelNamePerLineExactMatch')" class="col-span-full" :disabled="disabled" @update:model-value="patch(entry.key, { models: $event })" />
            </div>
            <div class="grid items-start gap-4" :class="{ 'sm:grid-cols-2': entry.hasOrder, 'pb-4': entry.invalidPolicy }">
              <ZFormItem v-if="entry.hasOrder" :label="t('plugins.bindings.executionOrder')">
                <ZInputNumber :model-value="entry.binding.order" :aria-label="t('plugins.bindings.executionOrder')" size="default" :min="-2147483648" :max="2147483647" :disabled="disabled" class="w-full" @update:model-value="patch(entry.key, { order: $event })" />
              </ZFormItem>
              <ZFormItem :label="t('plugins.bindings.whenPluginFails')" :error="entry.invalidPolicy ? policyError(entry) : undefined">
                <ZSelect
                  :ref="el => setSelector(`policy:${entry.key}`, el)"
                  :model-value="entry.binding.failurePolicy"
                  :options="failureOptions(entry)"
                  :disabled="disabled || !entry.invalidPolicy"
                  class="w-full"
                  @update:model-value="patch(entry.key, { failurePolicy: entry.fixedFailurePolicy })"
                />
              </ZFormItem>
            </div>
          </template>
        </article>
      </div>
    </section>
  </div>
</template>

<style scoped>
/* 三个多选框并排时，给折叠计数和搜索光标留出位置。 */
.request-filters :deep(.z-select__selection) {
  flex-wrap: nowrap;
}
.request-filters :deep(.z-select__tag .z-tag__content) {
  min-width: 0;
}
.request-filters :deep(input.z-select__trigger:not(:focus)) {
  min-width: 1ch;
  flex-basis: 1ch;
}
</style>
