<script setup lang="ts">
import type { EChartsOption } from 'echarts'
import type { EChartsType } from 'echarts/core'
import { useRafFn, useResizeObserver } from '@vueuse/core'
import { init } from 'echarts/core'
import { computed, onBeforeUnmount, shallowRef, useTemplateRef, watch } from 'vue'

import '@/plugins/echarts'

const props = withDefaults(
  defineProps<{
    option: EChartsOption
    height?: number
  }>(),
  {
    height: 240,
  },
)

const emit = defineEmits<{ ready: [chart: EChartsType] }>()
const chartElement = useTemplateRef<HTMLElement>('chart')
const chart = shallowRef<EChartsType>()
let pendingInitElement: HTMLElement | undefined

const style = computed(() => ({
  height: `${props.height}px`,
}))

function elementHasSize(element: HTMLElement) {
  return element.clientWidth > 0 && element.clientHeight > 0
}

function ensureChart(element: HTMLElement) {
  if (chart.value || !elementHasSize(element))
    return
  chart.value = init(element, undefined, { renderer: 'canvas' })
  applyOption(props.option)
  emit('ready', chart.value)
}

const { pause: pausePendingInit, resume: resumePendingInit } = useRafFn(
  () => {
    const element = pendingInitElement
    pendingInitElement = undefined
    if (element) {
      ensureChart(element)
    }
  },
  { immediate: false, once: true },
)

function cancelPendingInit() {
  pendingInitElement = undefined
  pausePendingInit()
}

function scheduleInit(element: HTMLElement) {
  pendingInitElement = element
  resumePendingInit()
}

function resize() {
  chart.value?.resize()
}

function applyOption(option: EChartsOption) {
  if (!chart.value)
    return
  // 保留同 ID 系列的图形状态，同时清理切换指标后失效的系列和坐标轴
  chart.value.setOption(option, {
    replaceMerge: ['series', 'xAxis', 'yAxis'],
  })
}

function dispose() {
  cancelPendingInit()
  chart.value?.dispose()
  chart.value = undefined
}

watch(
  () => props.option,
  (option) => {
    if (chart.value) {
      applyOption(option)
      return
    }
    if (chartElement.value) {
      scheduleInit(chartElement.value)
    }
  },
  { flush: 'post' },
)

watch(
  chartElement,
  (element) => {
    dispose()
    if (!element)
      return
    scheduleInit(element)
  },
  { immediate: true },
)

useResizeObserver(chartElement, () => {
  const element = chartElement.value
  if (!element)
    return

  if (chart.value) {
    resize()
    return
  }
  ensureChart(element)
})

onBeforeUnmount(dispose)
</script>

<template>
  <div ref="chart" class="w-full min-w-0" :style="style" />
</template>
