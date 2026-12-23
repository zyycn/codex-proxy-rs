<script setup lang="ts">
import type { UsageReasoningRecord } from './presenter'
import { Bot, SquareDashedBottomCode } from '@lucide/vue'

import { computed } from 'vue'

import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { usageReasoningEffort } from './presenter'

const props = defineProps<{
  record: UsageReasoningRecord
}>()

const effort = computed(() => usageReasoningEffort(props.record))
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <span
    v-if="effort || record.subagentKind"
    class="inline-flex items-center gap-1 whitespace-nowrap text-z-sm font-bold text-z-text"
  >
    <span v-if="effort">{{ effort }}</span>
    <IconHintPopover
      v-if="record.subagentKind"
      class="inline-flex shrink-0 text-z-purple-text"
      :label="t('usage.reasoning.subagentRequest')"
    >
      <Bot class="size-3.5" stroke-width="2.2" aria-hidden="true" />
    </IconHintPopover>
    <IconHintPopover
      v-if="record.subagentKind === 'review'"
      class="inline-flex shrink-0 text-z-purple-text"
      :label="t('usage.reasoning.reviewSubagentRequest')"
    >
      <SquareDashedBottomCode class="size-3.25" stroke-width="2.2" aria-hidden="true" />
    </IconHintPopover>
  </span>
  <span v-else class="text-z-sm text-z-text-tertiary">—</span>
</template>
