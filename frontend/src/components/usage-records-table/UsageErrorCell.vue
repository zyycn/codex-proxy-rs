<script setup lang="ts">
import type { UsageListRecord } from '@/api'
import { ZPopover, ZScrollbar } from '@codex-proxy/ui'
import { CheckCheck, CircleHelp, Network, Server, Unplug } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { formatDuration } from '@/utils/format'
import { usageErrorMessage, usageErrorOrigin, usageErrorSummary, usageErrorTitle } from './errors'

const props = defineProps<{ record: UsageListRecord }>()

const originIcons = {
  proxy: Network,
  upstream: Server,
  connection: Unplug,
  unknown: CircleHelp,
}

const { t } = useI18n({ useScope: 'global' })
const errorType = computed(() => props.record.errorKind || props.record.errorCode)
const origin = computed(() => usageErrorOrigin(props.record))
const outcome = computed(() => usageErrorTitle(props.record))
const summary = computed(() => usageErrorSummary(props.record))

const message = computed(() => usageErrorMessage(props.record, props.record.errorMessage, props.record.upstreamErrorMessage))
</script>

<template>
  <div class="min-w-0 py-0.5">
    <div class="flex min-w-0 items-center gap-1.5 text-z-xs text-z-text-secondary">
      <IconHintPopover
        class="inline-flex size-5 shrink-0 items-center justify-center"
        :class="origin.className"
        :label="origin.hint ? `${origin.label} · ${origin.hint}` : origin.label"
      >
        <component :is="originIcons[origin.kind]" class="size-3.5" aria-hidden="true" />
      </IconHintPopover>
      <span class="truncate">
        <span class="font-emphasis">{{ outcome }}</span>
        <span v-if="record.upstreamStatusCode != null" class="ms-1.5 font-mono">
          {{ t('usage.error.upstreamHttpStatus', { status: record.upstreamStatusCode }) }}
        </span>
        <span v-if="record.clientStatusCode != null && record.clientStatusCode !== record.upstreamStatusCode" class="ms-1.5 font-mono">
          {{ t('usage.error.clientHttpStatus', { status: record.clientStatusCode }) }}
        </span>
      </span>
      <IconHintPopover v-if="record.recovered" class="inline-flex shrink-0 text-z-success-text" :label="t('usage.error.recovered')">
        <CheckCheck class="size-4" :stroke-width="2.25" aria-hidden="true" />
      </IconHintPopover>
    </div>
    <ZPopover class="mt-1 flex!" :trigger="['hover', 'click']" :show-after="500" placement="top-start" role="tooltip">
      <template #reference="{ id, open }">
        <button
          type="button"
          class="block min-w-0 cursor-pointer truncate rounded-z-sm border-0 bg-transparent p-0 text-left text-z-sm font-medium text-z-text focus-visible:ring-2 focus-visible:ring-z-control-outline"
          :aria-expanded="open"
          :aria-describedby="open ? id : undefined"
          translate="no"
        >
          <template v-if="errorType && errorType !== summary">
            <code class="font-mono text-z-xs text-z-text-secondary">{{ errorType }}</code>
            <span class="mx-1 text-z-text-secondary" aria-hidden="true">·</span>
          </template>
          <span>{{ summary }}</span>
        </button>
      </template>
      <ZScrollbar class="w-max max-w-[min(26rem,calc(100vw-2rem))]" max-height="min(18rem, 60dvh)">
        <div class="grid gap-1 px-3 py-2 text-z-sm leading-relaxed whitespace-pre-wrap select-text wrap-anywhere" translate="no">
          <span v-if="record.errorKind">
            {{ t('usage.error.failureClassification') }} · <code class="font-emphasis">{{ record.errorKind }}</code>
          </span>
          <span v-if="record.errorCode && record.errorCode !== record.errorKind">
            {{ t('usage.error.errorCode') }} · <code>{{ record.errorCode }}</code>
          </span>
          <span v-if="record.websocketCloseCode != null">
            {{ t('usage.error.websocketCloseCode') }} · <code>{{ record.websocketCloseCode }}</code>
          </span>
          <span v-if="record.retryAfterMs != null">
            {{ t('usage.error.retryAfter') }} · <code>{{ formatDuration(record.retryAfterMs) }}</code>
          </span>
          <span>{{ t('usage.error.errorMessage') }} · {{ message }}</span>
        </div>
      </ZScrollbar>
    </ZPopover>
  </div>
</template>
