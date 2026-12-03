<script setup lang="ts">
import { transition, TransitionPresets, usePreferredReducedMotion } from '@vueuse/core'
import { computed, shallowRef, watch } from 'vue'

type MetricValueFormatter = (value: number) => string

const props = withDefaults(
  defineProps<{
    value: string
    rawValue?: number | null
    formatter?: MetricValueFormatter
    duration?: number
  }>(),
  {
    rawValue: null,
    duration: 520,
  },
)

const preferredMotion = usePreferredReducedMotion()
const hasAnimatedValue = computed(
  () =>
    typeof props.rawValue === 'number'
    && Number.isFinite(props.rawValue)
    && Boolean(props.formatter),
)
const sourceValue = computed(() => (hasAnimatedValue.value
  ? (props.rawValue ?? 0)
  : 0))
const disabled = computed(() => preferredMotion.value === 'reduce' || !hasAnimatedValue.value)
const animatedValue = shallowRef(sourceValue.value)

watch([sourceValue, disabled], ([value, isDisabled], _, onCleanup) => {
  let cancelled = false
  onCleanup(() => {
    cancelled = true
  })

  // 禁用动画期间也同步显示起点，恢复动画时不能退回旧值
  if (isDisabled || value === animatedValue.value) {
    animatedValue.value = value
    return
  }

  void transition(animatedValue, animatedValue.value, value, {
    duration: props.duration,
    easing: TransitionPresets.easeOutCubic,
    abort: () => cancelled,
  })
})

const displayValue = computed(() =>
  hasAnimatedValue.value && props.formatter
    ? props.formatter(animatedValue.value)
    : props.value,
)
</script>

<template>
  <span>{{ displayValue }}</span>
</template>
