<script setup lang="ts">
import { ZSelect } from '@codex-proxy/ui'
import { computed } from 'vue'
import { t } from '@/i18n'

const props = defineProps<{ label: string, nextDay?: boolean, disabled?: boolean, displayTime?: string }>()
const time = defineModel<string>({ required: true })
function options(count: number) {
  return Array.from({ length: count }, (_, n) => {
    const value = String(n).padStart(2, '0')
    return { value, label: value }
  })
}
const hours = options(24)
const minutes = options(60)
const hour = computed({
  get: () => (props.displayTime ?? time.value).slice(0, 2),
  set: (value: string | undefined) => {
    if (value)
      time.value = value + time.value.slice(2)
  },
})
const minute = computed({
  get: () => (props.displayTime ?? time.value).slice(3),
  set: (value: string | undefined) => {
    if (value)
      time.value = time.value.slice(0, 3) + value
  },
})
</script>

<template>
  <fieldset class="m-0 min-w-0 border-0 p-0">
    <legend class="mb-1.5 p-0 text-z-sm font-semibold">
      {{ props.label }}<span v-if="nextDay" class="ml-1 text-z-xs text-z-primary">{{ t('accounts.schedule.nextDay') }}</span>
    </legend>
    <div class="grid grid-cols-[minmax(0,1fr)_0.5rem_minmax(0,1fr)] items-center gap-1 font-mono tabular-nums">
      <ZSelect v-model="hour" :disabled="disabled" :options="hours" size="small" :aria-label="label + t('accounts.schedule.hours')" />
      <span aria-hidden="true" class="text-z-text-secondary">:</span>
      <ZSelect v-model="minute" :disabled="disabled" :options="minutes" size="small" :aria-label="label + t('accounts.schedule.minutes')" />
    </div>
  </fieldset>
</template>
