<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { usageTransportType, usageTransportTypeClass } from './presenter'

const props = defineProps<{
  upstream?: string | null
  client?: string | null
}>()
const { t } = useI18n({ useScope: 'global' })
const upstream = computed(() => usageTransportType(props.upstream))
const client = computed(() => usageTransportType(props.client))
const transports = computed(() => upstream.value === client.value
  ? [upstream.value]
  : [upstream.value, client.value])
const description = computed(() => t('usage.transportDirection', {
  upstream: upstream.value,
  client: client.value,
}))
</script>

<template>
  <IconHintPopover class="inline-flex items-center overflow-hidden rounded-full" :label="description">
    <span
      v-for="transport in transports"
      :key="transport"
      class="inline-flex h-6 min-w-10 items-center justify-center px-2 font-mono text-z-sm leading-none font-bold"
      :class="usageTransportTypeClass(transport)"
    >
      {{ transport }}
    </span>
  </IconHintPopover>
</template>
