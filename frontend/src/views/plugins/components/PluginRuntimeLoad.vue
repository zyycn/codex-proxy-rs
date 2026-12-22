<script setup lang="ts">
import type { PluginInstanceRuntimeLoad } from '@/api'
import { ZCollapse, ZCollapseItem } from '@codex-proxy/ui'
import { ChevronDown } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import PluginHelpPopover from './PluginHelpPopover.vue'

const props = defineProps<{ load: PluginInstanceRuntimeLoad, revision: number | null }>()
const { t } = useI18n({ useScope: 'global' })

const values = computed(() => [
  {
    label: t('plugins.runtime.activeCalls'),
    value: props.load.activeCalls,
  },
  {
    label: t('plugins.runtime.executingCalls'),
    value: props.load.executingCalls,
  },
  {
    label: t('plugins.runtime.queuedCalls'),
    value: props.load.queuedCalls,
  },
  {
    label: t('plugins.runtime.resumingCalls'),
    value: props.load.resumingCalls,
  },
  {
    label: t('plugins.runtime.pendingCallbacks'),
    value: props.load.pendingCallbacks,
  },
  {
    label: t('plugins.runtime.activeStreams'),
    value: props.load.activeStreams,
  },
])

const summary = computed(() => values.value.every(item => item.value === 0)
  ? t('plugins.runtime.idle')
  : t('plugins.runtime.inFlightSummary', { count: props.load.activeCalls }))
</script>

<template>
  <section class="flex items-start gap-2 text-z-xs" :aria-label="t('plugins.runtime.title')">
    <ZCollapse class="flex-1">
      <ZCollapseItem :title="t('plugins.runtime.title')">
        <template #icon="{ isActive }">
          <span class="inline-flex items-center gap-2">
            {{ summary }}
            <ChevronDown class="size-3.5 shrink-0 transition-transform duration-z-base motion-reduce:transition-none" :class="{ 'rotate-180': isActive }" aria-hidden="true" />
          </span>
        </template>
        <dl class="m-0 grid grid-cols-2 gap-x-4 gap-y-2 sm:grid-cols-3">
          <div v-for="item in values" :key="item.label" class="flex min-w-0 items-baseline gap-2">
            <dt class="text-z-text-secondary">
              {{ item.label }}
            </dt>
            <dd class="m-0 shrink-0 font-mono text-z-text tabular-nums">
              {{ item.value }}
            </dd>
          </div>
        </dl>
      </ZCollapseItem>
    </ZCollapse>
    <PluginHelpPopover :label="t('plugins.runtime.helpTitle')" class="h-z-control!">
      <p v-if="revision !== null" class="font-emphasis text-z-text">
        {{ t('plugins.runtime.revision', { revision }) }}
      </p>
      <p>
        {{ t('plugins.runtime.description') }}
      </p>
    </PluginHelpPopover>
  </section>
</template>
