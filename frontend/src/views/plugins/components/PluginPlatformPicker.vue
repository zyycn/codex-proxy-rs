<script setup lang="ts">
import { ZSelect } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatProviderLabel, isBuiltinProvider, PROVIDER_IDS, providerIcon } from '@/providers/catalog'

const props = defineProps<{ adapter: boolean, disabled?: boolean }>()
const selected = defineModel<string[]>({ required: true })
const { t } = useI18n({ useScope: 'global' })

const options = computed(() => {
  // 上游适配器只接受这两个平台，其他阶段保留手动输入平台标识的能力。
  const supported = props.adapter
    ? PROVIDER_IDS.filter(id => id === 'openai' || id === 'xai')
    : PROVIDER_IDS
  return [
    ...new Set([
      ...supported,
      ...selected.value,
    ]),
  ].map(value => ({
    value,
    label: isBuiltinProvider(value)
      ? formatProviderLabel(value)
      : value,
  }))
})

function update(values: string[]) {
  const ids = values.flatMap(value => selected.value.includes(value)
    ? [value]
    : value.split(/[,\n]/).map((raw) => {
        const id = raw.trim()
        return isBuiltinProvider(id.toLowerCase())
          ? id.toLowerCase()
          : id
      }))
  selected.value = [
    ...new Set(ids.filter(Boolean)),
  ]
}
</script>

<template>
  <ZSelect
    :model-value="selected"
    :options="options"
    multiple
    collapse-tags
    collapse-tags-tooltip
    :filterable="!adapter"
    :allow-create="!adapter"
    default-first-option
    :reserve-keyword="false"
    :disabled="disabled"
    :aria-label="t('plugins.bindings.providerScope')"
    :placeholder="t('common.values.unlimited')"
    class="w-full min-w-0 [&_input]:placeholder:font-emphasis!"
    @update:model-value="update"
  >
    <template #option="{ option }">
      <component :is="providerIcon(option.value)" class="size-4 shrink-0" aria-hidden="true" />
      <span class="min-w-0 truncate">{{ option.label }}</span>
    </template>
  </ZSelect>
</template>
