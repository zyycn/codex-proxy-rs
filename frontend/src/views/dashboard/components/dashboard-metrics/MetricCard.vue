<script setup lang="ts">
import type { EChartsOption } from 'echarts'

import type { MetricCardView } from './cards'
import type { MetricTone } from '@/utils/metric'
import { ZCard, ZMotionIcon } from '@codex-proxy/ui'
import { usePreferredReducedMotion } from '@vueuse/core'

import { computed } from 'vue'

import AnimatedMetricValue from '@/components/AnimatedMetricValue.vue'
import BaseChart from '@/components/base-chart/index.vue'
import { useThemeColor } from '@/composables/useThemeColor'
import { metricToneIconClasses, metricToneValueClasses } from '@/utils/metric'

const props = defineProps<{
  metric: MetricCardView
}>()

const trendToneClasses: Record<MetricTone, string> = {
  normal: 'bg-z-text-tertiary',
  info: 'bg-z-info-text',
  success: 'bg-z-success-text',
  warning: 'bg-z-warning-text',
  danger: 'bg-z-error-text',
}

const themeColor = useThemeColor()
const preferredMotion = usePreferredReducedMotion()
const sparklineColorTokens: Record<MetricTone, { token: string, fallback: string }> = {
  normal: { token: 'color-blue-solid', fallback: '#5983F4' },
  info: { token: 'color-blue-solid', fallback: '#5983F4' },
  success: { token: 'color-green-solid', fallback: '#12B981' },
  warning: { token: 'color-orange-solid', fallback: '#F59E0B' },
  danger: { token: 'color-error', fallback: '#EF4444' },
}

const sparklineOption = computed<EChartsOption | null>(() => {
  const values = (props.metric.sparkline?.values ?? []) as number[]
  if (values.length < 2)
    return null

  const colorToken = sparklineColorTokens[props.metric.sparkline?.tone ?? 'normal']
  const color = themeColor(colorToken.token, colorToken.fallback)
  return {
    animation: preferredMotion.value !== 'reduce',
    animationDuration: 0,
    animationDurationUpdate: 420,
    animationEasingUpdate: 'cubicOut',
    grid: { left: 0, right: 0, top: 4, bottom: 4 },
    xAxis: {
      type: 'category',
      show: false,
      data: values.map((_, index) => index),
    },
    yAxis: {
      type: 'value',
      show: false,
      min: 'dataMin',
      max: 'dataMax',
    },
    series: [
      {
        id: 'metric-trend',
        type: 'line',
        data: values,
        smooth: true,
        symbol: 'none',
        lineStyle: { color, width: 1.75, opacity: 0.9 },
        areaStyle: {
          color: {
            type: 'linear',
            x: 0,
            y: 0,
            x2: 0,
            y2: 1,
            colorStops: [
              { offset: 0, color: `${color}18` },
              { offset: 1, color: `${color}00` },
            ],
          },
        },
      },
    ],
    tooltip: { show: false },
  }
})
</script>

<template>
  <ZCard as="article" padding="compact" class="@container/metric min-h-38.5 w-full min-w-0">
    <div class="flex items-start justify-between gap-2">
      <div class="max-w-full shrink-0">
        <div class="flex items-start gap-3">
          <ZMotionIcon
            class="inline-flex size-8.5 shrink-0 items-center justify-center rounded-z-lg"
            :class="metricToneIconClasses[metric.tone]"
            aria-hidden="true"
          >
            <component :is="metric.icon" :size="18" />
          </ZMotionIcon>
          <span class="mt-1 text-z leading-[1.15] font-emphasis text-z-text-secondary">{{ metric.title }}</span>
        </div>

        <div class="mt-3.25 flex min-h-7.75 items-end gap-2">
          <strong class="min-w-0 font-mono text-[28px] leading-[1.05] font-heavy wrap-anywhere tabular-nums text-z-text">
            <AnimatedMetricValue :value="metric.value" :raw-value="metric.valueRaw" :formatter="metric.valueFormatter" />
          </strong>
          <i
            v-if="metric.trend && metric.trend.direction !== 'flat'"
            class="mb-1.25 block size-3 shrink-0"
            :class="[
              trendToneClasses[metric.trend.tone],
              metric.trend.direction === 'up'
                ? '[clip-path:polygon(50%_0,100%_58%,66%_58%,66%_100%,34%_100%,34%_58%,0_58%)]'
                : '[clip-path:polygon(34%_0,66%_0,66%_42%,100%_42%,50%_100%,0_42%,34%_42%)]',
            ]"
          />
        </div>
      </div>
      <div v-if="sparklineOption" class="pointer-events-none mt-3 mr-2 h-16 w-[42%] min-w-0">
        <BaseChart :option="sparklineOption" :height="64" />
      </div>
    </div>

    <dl class="mt-3 flex min-h-7.5 flex-wrap items-center justify-between gap-x-2 gap-y-0.5 rounded-z-lg bg-z-fill-alter/70 px-2 py-0.75 @xs/metric:px-3">
      <div
        v-for="detail in metric.details"
        :key="detail.label"
        class="flex min-w-0 items-baseline gap-1.5 last:ml-auto @xs/metric:gap-2.5"
      >
        <dt class="text-z-xs leading-none font-emphasis text-z-text-quaternary">
          {{ detail.label }}
        </dt>
        <dd
          class="m-0 font-mono text-xs leading-none font-bold wrap-anywhere tabular-nums"
          :class="detail.tone ? metricToneValueClasses[detail.tone] : undefined"
        >
          {{ detail.value }}
        </dd>
      </div>
    </dl>
  </ZCard>
</template>
