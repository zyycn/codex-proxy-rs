<script setup lang="ts">
import { formatTimeAgoIntl, useIntervalFn } from '@vueuse/core'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{ value: string | null }>()
const { locale, t } = useI18n({ useScope: 'global' })
const shortTimeUnits: Record<string, string> = {
  sec: 's',
  min: 'min',
  hr: 'h',
  day: 'd',
}

const lastUsedAt = computed(() => props.value
  ? new Date(props.value)
  : null)
const now = shallowRef(Date.now())
const interval = computed(() => lastUsedAt.value && now.value - lastUsedAt.value.getTime() < 60_000
  ? 1000
  : 30_000)
const { pause, resume } = useIntervalFn(() => {
  now.value = Date.now()
}, interval, { immediate: false, immediateCallback: true })

// 表格复用单元格时，新记录可能晚于上次计时，需立即按当前时间重算
watch(lastUsedAt, (value) => {
  if (value)
    resume()
  else
    pause()
}, { immediate: true })

const display = computed(() => {
  if (!lastUsedAt.value)
    return ''
  if (now.value - lastUsedAt.value.getTime() < 1000)
    return t('common.time.justNow')

  return formatTimeAgoIntl(lastUsedAt.value, {
    locale: locale.value,
    relativeTimeFormatOptions: { numeric: 'auto', style: 'short' },
    joinParts(parts) {
      return parts.map((part) => {
        if (locale.value !== 'en' || part.type !== 'literal')
          return part.value
        return part.value.replace(/\s+(sec|min|hr|day)s?\b\.?/g, (_, unit: string) => ` ${shortTimeUnits[unit] ?? unit}`)
      }).join('')
    },
  }, now.value)
})
</script>

<template>
  <span v-if="display" class="whitespace-nowrap">{{ display }}</span>
</template>
