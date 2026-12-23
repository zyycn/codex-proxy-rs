<script setup lang="ts">
import type { UsageListRecord } from '@/api'

import { ArrowDown, ArrowUp } from '@lucide/vue'

import { computed } from 'vue'

import { useI18n } from 'vue-i18n'
import { usageTokenDetails } from './presenter'
import UsageCacheIcon from './UsageCacheIcon.vue'
import UsageDetailPopover from './UsageDetailPopover.vue'

const props = defineProps<{
  record: Pick<UsageListRecord, 'tokenDetails'>
}>()

const { t } = useI18n({ useScope: 'global' })

const tokenDetails = computed(() => usageTokenDetails(props.record.tokenDetails))
const tokenItems = computed(() => [
  {
    label: t('usage.tokens.enterToken'),
    value: tokenDetails.value.freshInputTokensDisplay,
  },
  {
    label: t('usage.tokens.outputToken'),
    value: tokenDetails.value.outputTokensDisplay,
  },
  {
    label: t('usage.tokens.cacheReadTokens'),
    value: tokenDetails.value.cachedInputTokensDisplay,
  },
  {
    label: t('usage.request.cacheWrites'),
    value: tokenDetails.value.cacheWriteInputTokensDisplay,
  },
  {
    label: t('usage.tokens.reasoningToken'),
    value: tokenDetails.value.reasoningOutputTokensDisplay,
  },
  {
    label: t('usage.request.totalInput'),
    value: tokenDetails.value.inputTokensDisplay,
  },
  {
    label: t('usage.page.cacheHitRate'),
    value: tokenDetails.value.cacheHitRateDisplay,
  },
])
</script>

<template>
  <div class="@container/token flex items-center justify-end">
    <div class="flex flex-col items-end gap-1.5 pe-1.5 font-mono text-z-sm leading-tight font-bold tabular-nums text-z-text @max-[152px]/token:pe-0.5">
      <div class="flex items-center gap-2 @max-[152px]/token:gap-1">
        <span class="inline-flex items-center gap-1 text-z-success-text @max-[152px]/token:gap-0.5">
          <ArrowDown class="size-3" />
          {{ tokenDetails.freshInputTokensDisplay }}
        </span>
        <span class="inline-flex items-center gap-1 text-z-info-text @max-[152px]/token:gap-0.5">
          <ArrowUp class="size-3" />
          {{ tokenDetails.outputTokensDisplay }}
        </span>
      </div>
      <div class="flex items-center gap-1" :class="tokenDetails.cacheHitRate ? 'text-z-orange-text' : 'text-z-text-tertiary'">
        <UsageCacheIcon :rate="tokenDetails.cacheHitRate" />
        <span :class="{ 'text-z-text-secondary': tokenDetails.cachedInputTokens == null }">
          {{ tokenDetails.cachedInputTokens == null ? '—' : tokenDetails.cachedInputTokensDisplay }}
        </span>
        <span class="sr-only">{{ t('usage.page.cacheHitRate') }} {{ tokenDetails.cacheHitRateDisplay }}</span>
      </div>
    </div>

    <UsageDetailPopover :title="t('usage.tokens.tokenDetails')" :trigger-label="t('usage.tokens.viewTokenDetails')">
      <div class="grid gap-1.5 text-z-text-secondary">
        <div v-for="item in tokenItems" :key="item.label" class="flex justify-between gap-4">
          <span class="whitespace-nowrap">{{ item.label }}</span>
          <span class="whitespace-nowrap font-mono font-heavy text-z-text">
            {{ item.value }}
          </span>
        </div>
      </div>
      <div class="mt-1 flex justify-between border-t border-z-split pt-2">
        <span class="whitespace-nowrap text-z-text-secondary">{{ t('usage.request.total') }}</span>
        <span class="whitespace-nowrap font-mono font-heavy text-z-info-text">
          {{ tokenDetails.totalTokensDisplay }}
        </span>
      </div>
    </UsageDetailPopover>
  </div>
</template>
