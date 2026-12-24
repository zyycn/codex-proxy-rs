<script setup lang="ts">
import { ZIconButton } from '@codex-proxy/ui'
import { ChevronRight } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  accountId: string
  expandedIds: readonly string[]
}>()
const emit = defineEmits<{
  toggle: [accountId: string]
}>()

const { t } = useI18n({ useScope: 'global' })
const expanded = computed(() => props.expandedIds.includes(props.accountId))
</script>

<template>
  <ZIconButton
    text
    size="small"
    class="size-6!"
    :aria-label="expanded ? t('accounts.page.collapseStatistics') : t('accounts.page.expandStatistics')"
    :aria-expanded="expanded"
    @click.stop="emit('toggle', accountId)"
  >
    <ChevronRight class="size-4 transition-transform" :class="expanded && 'rotate-90'" />
  </ZIconButton>
</template>
