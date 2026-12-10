<script setup lang="ts">
import type { UsageModelRecord } from './presenter'
import { CornerDownRight } from '@lucide/vue'

import { computed } from 'vue'

import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { usageModelDisplay } from './presenter'

const props = defineProps<{
  record: UsageModelRecord
}>()

const { t } = useI18n({ useScope: 'global' })
const modelDisplay = computed(() => usageModelDisplay(props.record))
</script>

<template>
  <div class="inline-grid max-w-full gap-1">
    <code
      class="block max-w-full truncate font-mono text-z-sm leading-none font-heavy text-z-text"
    >
      {{ modelDisplay.primary }}
    </code>
    <div
      v-if="modelDisplay.secondary"
      class="flex min-w-0 max-w-full items-center gap-1.25 text-z-text-secondary"
    >
      <IconHintPopover :label="t('usage.status.mappedModel', { secondary: modelDisplay.secondary })">
        <CornerDownRight
          class="size-3.25 shrink-0 text-z-blue-text"
          stroke-width="2.4"
          aria-hidden="true"
        />
      </IconHintPopover>
      <code class="block truncate font-mono text-z-xs leading-none font-bold">
        {{ modelDisplay.secondary }}
      </code>
    </div>
  </div>
</template>
