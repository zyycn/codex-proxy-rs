<script setup lang="ts">
import type { TimePickerValue } from '@codex-proxy/ui'
import { ZTimePicker } from '@codex-proxy/ui'
import { t } from '@/i18n'

const props = defineProps<{ label: string, nextDay?: boolean, disabled?: boolean, displayTime?: string }>()
const time = defineModel<string>({ required: true })

function updateTime(value: TimePickerValue) {
  if (!props.disabled && typeof value === 'string' && value)
    time.value = value
}
</script>

<template>
  <fieldset class="m-0 min-w-0 border-0 p-0">
    <legend class="mb-1.5 p-0 text-z-sm font-semibold">
      {{ props.label }}<span v-if="nextDay" class="ml-1 text-z-xs text-z-primary">{{ t('accounts.schedule.nextDay') }}</span>
    </legend>
    <ZTimePicker
      :model-value="displayTime ?? time" :disabled="disabled" :aria-label="label"
      format="HH:mm" value-format="HH:mm" :clearable="false" size="small" class="w-full"
      @update:model-value="updateTime"
    />
  </fieldset>
</template>
