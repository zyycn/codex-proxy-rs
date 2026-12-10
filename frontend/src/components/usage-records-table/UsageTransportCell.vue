<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { usageTransportType } from './presenter'
import UsageTransportBadge from './UsageTransportBadge.vue'

const props = defineProps<{
  upstream?: string | null
  client?: string | null
}>()
const { t } = useI18n({ useScope: 'global' })
const upstreamLabel = computed(() => usageTransportType(props.upstream))
const clientLabel = computed(() => usageTransportType(props.client))
const description = computed(() => t('usage.transportDirection', {
  upstream: upstreamLabel.value,
  client: clientLabel.value,
}))
</script>

<template>
  <IconHintPopover class="inline-flex items-center overflow-hidden rounded-full" :label="description">
    <UsageTransportBadge :transport="upstream" joined />
    <UsageTransportBadge v-if="upstreamLabel !== clientLabel" :transport="client" joined />
  </IconHintPopover>
</template>
