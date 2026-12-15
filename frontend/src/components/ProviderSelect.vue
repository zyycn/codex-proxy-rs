<script setup lang="ts" generic="Value extends string">
import type { SegmentedOption } from '@codex-proxy/ui'
import { ZButton, ZDropdown, ZMenuItem, ZSegmented } from '@codex-proxy/ui'
import { Check, ChevronDown } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatProviderLabel, PROVIDER_IDS, providerIcon } from '@/providers/catalog'

const props = withDefaults(defineProps<{
  providers?: readonly Value[]
  leadingOption?: SegmentedOption | SegmentedOption[]
  display?: 'icon' | 'label' | 'dropdown'
  size?: 'small' | 'default' | 'large'
  disabled?: boolean
  ariaLabel?: string
}>(), {
  display: 'icon',
  disabled: false,
})
const provider = defineModel<Value>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const options = computed<SegmentedOption[]>(() => [
  ...[props.leadingOption ?? []].flat(),
  ...(props.providers ?? PROVIDER_IDS).map(value => ({
    value,
    label: formatProviderLabel(value),
    icon: providerIcon(value),
  })),
])
const selected = computed(() => options.value.find(option => option.value === provider.value))
const style = computed(() => props.display === 'icon'
  ? { width: `${options.value.length * 40 + 4}px` }
  : undefined)

function selectProvider(value: string) {
  if (options.value.some(option => option.value === value))
    provider.value = value as Value
}
</script>

<template>
  <ZDropdown v-if="display === 'dropdown'" placement="bottom-end" menu-class="grid min-w-40 gap-1 p-1.5">
    <template #reference="{ trigger }">
      <ZButton
        v-bind="trigger"
        variant="plain"
        :size="size"
        :disabled="disabled"
        :aria-label="ariaLabel ?? t('common.providers.select')"
        :aria-description="selected?.label"
        class="px-2.5!"
      >
        <component :is="selected.icon" v-if="selected?.icon" class="size-4" aria-hidden="true" />
        <ChevronDown class="size-3.5" aria-hidden="true" />
      </ZButton>
    </template>
    <ZMenuItem
      v-for="option in options"
      :key="option.value"
      :aria-current="option.value === provider"
      :disabled="disabled || option.disabled"
      class="aria-current:bg-z-control-item-bg-active aria-current:text-z-primary-text"
      @click="selectProvider(option.value)"
    >
      <template #icon>
        <component :is="option.icon" v-if="option.icon" class="size-4" aria-hidden="true" />
      </template>
      <span class="flex items-center justify-between gap-3">
        {{ option.label }}
        <Check v-if="option.value === provider" class="size-4" aria-hidden="true" />
      </span>
    </ZMenuItem>
  </ZDropdown>
  <ZSegmented
    v-else
    :class="{ '[&_svg]:size-3.25': display === 'icon' }"
    :model-value="provider"
    :options="options"
    :display="display"
    :size="size"
    :disabled="disabled"
    :aria-label="ariaLabel ?? t('common.providers.select')"
    :style="style"
    @update:model-value="selectProvider"
  />
</template>
