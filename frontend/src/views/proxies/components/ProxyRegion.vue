<script setup lang="ts">
import type { OutboundProxyRecord } from '@/api'

import { Globe } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { countryFlagUrl, countryName, proxyExitLocation } from '@/utils/proxyLocation'

const props = defineProps<{ proxy: OutboundProxyRecord }>()

const { t } = useI18n({ useScope: 'global' })

const location = computed(() => proxyExitLocation(props.proxy))
const customLocation = computed(() => props.proxy.autoLocation ? null : props.proxy.location)
const customLabel = computed(() => customLocation.value
  ? `${countryName(customLocation.value.country)} · ${customLocation.value.city}`
  : '')
const flag = computed(() => location.value
  ? countryFlagUrl(location.value.country)
  : undefined)
const label = computed(() => {
  if (props.proxy.lastTest?.success === false)
    return t('proxies.region.connectionFailed')
  if (location.value)
    return `${countryName(location.value.country)} · ${location.value.city}`
  const detection = props.proxy.lastTest?.location
  if (detection?.status === 'conflict')
    return t('proxies.region.regionalConflict')
  if (detection?.status === 'failed')
    return t('proxies.region.parsingFailed')
  return t('proxies.region.exitNotRecognized')
})
</script>

<template>
  <span class="grid min-w-0 grid-cols-[1.125rem_minmax(0,1fr)] items-center gap-x-2 gap-y-1" :class="location ? 'text-z-text' : 'text-z-text-tertiary'">
    <img v-if="flag" :src="flag" alt="" aria-hidden="true" class="size-4.5 shrink-0" loading="lazy" decoding="async">
    <Globe v-else class="size-4 shrink-0 text-z-text-tertiary" aria-hidden="true" />
    <span class="truncate">{{ label }}</span>
    <span v-if="customLocation" class="col-start-2 truncate text-z-xs text-z-text-secondary">
      {{ t('proxies.region.custom', { customLabel }) }}
    </span>
  </span>
</template>
