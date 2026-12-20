<script setup lang="ts">
import type { AccountUsageWindowVariant } from './presenter'

import type { AccountQuotaWindow } from '@/api'
import { ZProgress } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountRequestTimeline from '../AccountRequestTimeline.vue'
import { resolveAccountUsageWindowPresentation } from './presenter'

const props = withDefaults(
  defineProps<{
    window?: AccountQuotaWindow
    variant?: AccountUsageWindowVariant
    showLocalValue?: boolean
    showPercentage?: boolean
  }>(),
  {
    variant: 'detail',
    showLocalValue: true,
    showPercentage: true,
  },
)

const { t } = useI18n({ useScope: 'global' })

const view = computed(() => resolveAccountUsageWindowPresentation({
  window: props.window,
  variant: props.variant,
  showLocalValue: props.showLocalValue,
}))
</script>

<template>
  <div :class="view.classes.root">
    <template v-if="view.mode === 'quota' && window">
      <div :class="view.classes.header">
        <span
          class="min-w-0"
          :class="view.classes.label"
        >
          {{ view.label }}
        </span>
        <span
          v-if="view.compactValues"
          class="flex shrink-0 items-baseline justify-end gap-1.5 font-mono tabular-nums"
        >
          <span
            v-if="view.quota.localUsageVisible"
            class="text-right text-z-text-quaternary"
            :class="view.classes.value"
          >
            {{ view.quota.localUsageDisplay }}
          </span>
          <span
            v-if="showPercentage && view.quota.valueVisible"
            class="text-right"
            :class="[view.classes.value, view.quota.percentTextClass]"
          >
            {{ window.usedPercentDisplay }}
          </span>
        </span>
        <span
          v-else
          class="flex shrink-0 items-baseline justify-end gap-1.5 font-mono tabular-nums"
        >
          <span
            v-if="view.quota.localUsageVisible"
            class="text-z-text-quaternary"
            :class="view.classes.value"
          >
            {{ view.quota.localUsageDisplay }}
          </span>
          <span
            v-if="showPercentage && view.quota.valueVisible"
            :class="[view.classes.value, view.quota.percentTextClass]"
          >
            {{ window.usedPercentDisplay }}
          </span>
        </span>
      </div>
      <ZProgress
        v-bind="view.quota.progress"
        class="col-span-full"
        :class="view.classes.trackOffset"
        :stroke-width="view.strokeWidth"
        :aria-label="view.ariaLabel"
        :aria-valuenow="window.stale ? undefined : window.usedPercent ?? undefined"
        :aria-valuetext="window.usedPercentDisplay"
      />
      <div
        v-if="view.quota.resetVisible"
        class="mt-3 text-z-sm font-emphasis text-z-text-secondary"
      >
        {{ t('accounts.quota.resets', { resetAtDisplay: window.resetAtDisplay }) }}
      </div>
    </template>

    <template v-else-if="view.mode === 'local'">
      <div :class="view.classes.header">
        <span class="min-w-0" :class="view.classes.label">
          {{ view.local.label }}
        </span>
        <strong
          v-if="view.local.requestValueVisible"
          class="shrink-0 font-mono tabular-nums text-z-text"
          :class="view.classes.value"
        >
          {{ view.local.requestDisplay }}
        </strong>
      </div>
      <AccountRequestTimeline
        class="col-span-full"
        :bars="view.local.requestBars"
        :label="view.local.timelineTitle"
        :class="view.classes.trackOffset"
        :style="{ height: `${view.strokeWidth}px` }"
      />
    </template>

    <template v-else>
      <div :class="view.classes.header" aria-hidden="true">
        <span class="h-3.5" />
      </div>
      <ZProgress
        v-bind="view.quota.progress"
        class="col-span-full"
        :class="view.classes.trackOffset"
        :stroke-width="view.strokeWidth"
        :aria-label="t('accounts.quota.unobserved')"
        :aria-valuenow="undefined"
      />
    </template>
  </div>
</template>
