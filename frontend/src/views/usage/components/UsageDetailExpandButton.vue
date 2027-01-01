<script setup lang="ts">
import { ZIconButton } from '@codex-proxy/ui'
import { ChevronRight } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{ name: string, expanded: boolean }>()
const emit = defineEmits<{ toggle: [] }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <ZIconButton
    text
    size="small"
    class="size-6!"
    :aria-label="expanded ? t('usage.request.collapseDetails', { name }) : t('usage.request.expandDetails', { name })"
    :aria-expanded="expanded"
    @click.stop="emit('toggle')"
  >
    <ChevronRight class="size-4 motion-safe:transition-transform" :class="{ 'rotate-90': expanded }" aria-hidden="true" />
  </ZIconButton>
</template>
