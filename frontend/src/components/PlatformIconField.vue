<script setup lang="ts">
import { ZFormItem, ZIconPicker } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatProviderLabel, providerIcon, providerIconName } from '@/providers/catalog'
import { platformIcon, platformIconOptions } from '@/providers/platformIcons'

const props = defineProps<{ disabled: boolean, provider?: string }>()
const model = defineModel<string>()
const { t } = useI18n({ useScope: 'global' })
const catalog = platformIconOptions.map(option => ({
  ...option,
  icon: platformIcon(option.value)!,
}))
const defaultIcon = computed(() => props.provider
  ? providerIconName(props.provider)
  : undefined)
const options = computed(() => props.provider && !defaultIcon.value
  ? [
      {
        value: '',
        label: formatProviderLabel(props.provider),
        icon: providerIcon(props.provider),
      },
      ...catalog,
    ]
  : catalog)
// 默认图标是有效展示值，只有用户选择才写入账号覆盖；未知 Provider 的空标识表示跟随默认
const selection = computed({
  get: () => model.value ?? defaultIcon.value ?? (props.provider ? '' : undefined),
  set: (value: string | undefined) => { model.value = value || undefined },
})
</script>

<template>
  <ZFormItem :label="t('accounts.platformIcon.label')">
    <ZIconPicker
      v-model="selection" :options="options" :disabled="disabled" :clearable="model !== undefined"
      :aria-label="t('accounts.platformIcon.label')"
      :placeholder="t('accounts.platformIcon.default')"
      :clear-label="t('accounts.platformIcon.clear')"
    />
  </ZFormItem>
</template>
