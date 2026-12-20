<script setup lang="ts">
import { usePreferredReducedMotion } from '@vueuse/core'
import { computed, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'

const props = withDefaults(
  defineProps<{
    updatedAt?: string
  }>(),
  {
    updatedAt: '',
  },
)

const { t } = useI18n({ useScope: 'global' })

const preferredMotion = usePreferredReducedMotion()
const heartbeatDot = useTemplateRef<HTMLElement>('heartbeatDot')
const heartbeatRing = useTemplateRef<HTMLElement>('heartbeatRing')
const statusLabel = computed(() =>
  props.updatedAt
    ? t('dashboard.refresh.lastUpdated', { updatedAt: props.updatedAt })
    : t('dashboard.refresh.waiting'),
)

watch(
  [
    () => props.updatedAt,
    preferredMotion,
  ],
  ([updatedAt, motion], [previousUpdatedAt], onCleanup) => {
    if (!updatedAt || updatedAt === previousUpdatedAt || motion === 'reduce')
      return

    const dot = heartbeatDot.value?.animate(
      [
        { transform: 'scale(0.72)', opacity: 0.55 },
        { transform: 'scale(1)', opacity: 1 },
      ],
      { duration: 420, easing: 'cubic-bezier(0.333333, 1.733333, 0.666667, 1)' },
    )
    const ring = heartbeatRing.value?.animate(
      [
        { transform: 'scale(0.55)', opacity: 0.34 },
        { transform: 'scale(2.65)', opacity: 0 },
      ],
      { duration: 650, easing: 'cubic-bezier(0.333333, 1, 0.666667, 1)' },
    )
    onCleanup(() => {
      dot?.cancel()
      ring?.cancel()
    })
  },
  { flush: 'post' },
)
</script>

<template>
  <span class="inline-flex items-center gap-1.75" :aria-label="statusLabel">
    <span class="relative inline-flex size-2 shrink-0 items-center justify-center">
      <span ref="heartbeatRing" class="absolute size-2 rounded-full bg-z-success opacity-0" />
      <span ref="heartbeatDot" class="relative size-1.5 rounded-full bg-z-success" />
    </span>
    <span>{{ t('dashboard.refresh.interval') }}</span>
  </span>
</template>
