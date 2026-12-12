<script setup lang="ts">
import { ZIconButton } from '@codex-proxy/ui'
import { RotateCcw } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  label: string
  token: string
  description?: string
  overridden?: boolean
}>()

const emit = defineEmits<{ reset: [] }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="flex min-w-0 items-center justify-between gap-1">
    <div class="min-w-0">
      <strong class="block text-z-sm font-bold wrap-anywhere text-z-text">{{ label }}</strong>
      <code class="mt-1 block truncate font-mono text-[10px] text-z-text-quaternary">{{ token }}</code>
      <p v-if="description" class="mt-1.5 mb-0 truncate text-[10px] leading-[1.45] font-emphasis text-z-text-secondary">
        {{ description }}
      </p>
    </div>
    <ZIconButton
      :class="{ invisible: !overridden }"
      :disabled="!overridden"
      :aria-label="t('appearance.color.restoreDerivedValue', { label })"
      :icon="RotateCcw"
      size="small"
      type="primary"
      @click="emit('reset')"
    />
  </div>
</template>
