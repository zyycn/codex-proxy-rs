<script setup lang="ts">
import type { DashboardHealthTimeline, DashboardHealthTimelinePoint } from '@/api'

import { ZButton, ZCard, ZPopover } from '@codex-proxy/ui'
import { usePreferredReducedMotion, useResizeObserver } from '@vueuse/core'
import { computed, onBeforeUnmount, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { formatHealthCount, healthEligibleRequestCount, healthLegend, healthObservedRequestCount, healthStatusMeta } from './health'
import HealthTimelinePointPopover from './HealthTimelinePointPopover.vue'

const props = defineProps<{
  timeline: DashboardHealthTimeline
}>()

const { t } = useI18n({ useScope: 'global' })

const healthPopoverArrowSurfaceClasses = {
  top: 'bg-z-popover-header-bg',
  bottom: 'bg-z-bg-elevated',
}

const timelineGrid = useTemplateRef<HTMLElement>('timelineGrid')
const popoverAnchor = useTemplateRef<HTMLElement>('popoverAnchor')
const pointPopover = useTemplateRef<InstanceType<typeof ZPopover>>('pointPopover')
const preferredMotion = usePreferredReducedMotion()
const points = computed(() => props.timeline.points)
// 未取得时间桶时按常规日的 96 格保留非交互占位，不补造时间与请求数据
const pointCount = computed(() => points.value.length || 96)

const activePoint = shallowRef<DashboardHealthTimelinePoint>()
const popoverOpen = shallowRef(false)
const waveDistances = shallowRef(new Map<number, number>())
let anchorPosition = { x: 0, y: 0 }
let anchorFrame: number | undefined

function isInteractivePoint(point: DashboardHealthTimelinePoint) {
  return point.status !== 'future' && healthObservedRequestCount(point) > 0
}

function isActivePoint(point: DashboardHealthTimelinePoint) {
  return popoverOpen.value && activePoint.value?.bucketStart === point.bucketStart
}

function activatePoint(point: DashboardHealthTimelinePoint, pointIndex: number, event: Event) {
  if (!(event.currentTarget instanceof HTMLElement))
    return
  if (!isInteractivePoint(point)) {
    closePointPopover()
    return
  }

  const anchor = event.currentTarget
  const opening = !popoverOpen.value
  activePoint.value = point
  updatePointWave(pointIndex)
  positionPointAnchor(anchor, opening)
  popoverOpen.value = true
}

function positionPointAnchor(button: HTMLElement, immediate: boolean) {
  const anchor = popoverAnchor.value
  const grid = timelineGrid.value
  if (!anchor || !grid)
    return

  const buttonRect = button.getBoundingClientRect()
  const gridRect = grid.getBoundingClientRect()
  const x = buttonRect.left + buttonRect.width / 2 - gridRect.left - 0.5
  const y = buttonRect.top - gridRect.top

  stopPointAnchor()
  if (immediate || preferredMotion.value === 'reduce') {
    movePointAnchor(anchor, x, y)
    return
  }

  // 快速划过多个时间格时，从当前显示位置继续移动。
  const from = anchorPosition
  const start = performance.now()
  const tick = (now: number) => {
    const time = Math.min(1, Math.max(0, (now - start) / 160))
    const progress = 1 - (1 - time) ** 4
    movePointAnchor(anchor, from.x + (x - from.x) * progress, from.y + (y - from.y) * progress)
    anchorFrame = time < 1
      ? requestAnimationFrame(tick)
      : undefined
  }
  anchorFrame = requestAnimationFrame(tick)
}

function movePointAnchor(anchor: HTMLElement, x: number, y: number) {
  anchorPosition = { x, y }
  anchor.style.transform = `translate(${x}px, ${y}px)`
  // 不支持原生锚点定位时，面板与箭头也要逐帧跟随。
  pointPopover.value?.updatePosition()
}

function stopPointAnchor() {
  if (anchorFrame !== undefined)
    cancelAnimationFrame(anchorFrame)
  anchorFrame = undefined
}

function closePointPopover() {
  pointPopover.value?.close()
}

function timelineButtons() {
  return timelineGrid.value?.querySelectorAll<HTMLButtonElement>('[data-health-timeline-point]')
}

function updatePointWave(centerIndex: number) {
  const buttons = timelineButtons()
  const center = buttons?.[centerIndex]
  if (!buttons || !center)
    return

  const distances = new Map<number, number>()
  const row = center.offsetTop
  for (let index = centerIndex - 2; index <= centerIndex + 2; index++) {
    const point = points.value[index]
    if (point && isInteractivePoint(point) && buttons[index]?.offsetTop === row)
      distances.set(index, Math.abs(index - centerIndex))
  }
  waveDistances.value = distances
}

function pointAccessibilityLabel(point: DashboardHealthTimelinePoint) {
  const eligibleRequests = healthEligibleRequestCount(point)
  return t('usage.health.validRequestsAvailability', {
    time: point.time,
    label: healthStatusMeta.value[point.status].label,
    count: formatHealthCount(eligibleRequests),
    reliabilityDisplay: point.reliabilityDisplay,
  })
}

watch(popoverOpen, (open) => {
  if (!open) {
    waveDistances.value = new Map()
    stopPointAnchor()
  }
})

function refreshPointPosition() {
  if (!popoverOpen.value || !activePoint.value)
    return
  const index = points.value.findIndex(point => point.bucketStart === activePoint.value?.bucketStart)
  const button = timelineButtons()?.[index]
  if (button) {
    updatePointWave(index)
    positionPointAnchor(button, true)
  }
}

useResizeObserver(timelineGrid, refreshPointPosition)
watch(preferredMotion, refreshPointPosition)
onBeforeUnmount(stopPointAnchor)
</script>

<template>
  <ZCard as="article" :header="t('dashboard.health.title')" :description="t('dashboard.health.description')" class="w-full">
    <template #actions>
      <div class="flex w-full flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div
          class="flex max-w-full flex-wrap items-center gap-x-2 gap-y-1 text-z-xs leading-none font-emphasis text-z-text-quaternary"
        >
          <span
            v-for="item in healthLegend"
            :key="item.status"
            class="inline-flex h-3.5 items-center gap-1 align-middle leading-none"
          >
            <span class="block size-2 shrink-0 rounded-xs" :class="healthStatusMeta[item.status].cellClass" />
            <span class="block leading-none">{{ item.label }}</span>
          </span>
        </div>
        <div class="flex shrink-0 items-center gap-3">
          <strong
            class="font-mono text-sm leading-none font-heavy tabular-nums"
            :class="healthStatusMeta[timeline.status].valueClass"
          >
            {{ timeline.reliabilityDisplay }}
          </strong>
        </div>
      </div>
    </template>

    <template #body>
      <ZPopover
        ref="pointPopover"
        v-model="popoverOpen"
        trigger="hover"
        :show-after="0"
        :disabled="!activePoint"
        class="w-full! min-w-0"
        placement="top"
        :offset="12"
        :reference-element="popoverAnchor"
        :arrow-surface-class="healthPopoverArrowSurfaceClasses"
        @closed="activePoint = undefined"
      >
        <template #reference>
          <div class="relative flex w-full flex-col">
            <!-- 同一锚点连续追向各时间格，避免切换原生锚点时的位置跳变 -->
            <span ref="popoverAnchor" aria-hidden="true" class="pointer-events-none absolute left-0 top-0 h-5 w-px opacity-0" />
            <div
              ref="timelineGrid" class="grid w-full grid-cols-[repeat(var(--timeline-columns),minmax(0,1fr))] items-end gap-x-0.5 gap-y-1 sm:grid-cols-[repeat(var(--timeline-columns-wide),minmax(0,1fr))]"
              :style="{ '--timeline-columns': Math.ceil(pointCount / 2), '--timeline-columns-wide': pointCount }"
              :role="points.length ? undefined : 'img'"
              :aria-label="points.length ? undefined : healthStatusMeta.no_data.label"
            >
              <template v-if="!points.length">
                <span v-for="index in pointCount" :key="index" aria-hidden="true" class="flex h-5 items-center">
                  <span class="block h-3.5 w-full rounded-xs" :class="healthStatusMeta.no_data.cellClass" />
                </span>
              </template>
              <ZButton
                v-for="(point, pointIndex) in points"
                :key="point.bucketStart"
                data-health-timeline-point
                text
                :aria-disabled="!isInteractivePoint(point)"
                :tabindex="isInteractivePoint(point) ? 0 : -1"
                :aria-expanded="isActivePoint(point)"
                aria-haspopup="dialog"
                :aria-label="pointAccessibilityLabel(point)"
                class="group relative h-5! w-full min-w-0.5 bg-transparent! p-0! [&>span]:w-full"
                :class="isInteractivePoint(point) ? 'cursor-pointer' : 'cursor-default'"
                @mouseenter="activatePoint(point, pointIndex, $event)"
                @focus="activatePoint(point, pointIndex, $event)"
                @click="activatePoint(point, pointIndex, $event)"
              >
                <span
                  data-health-timeline-cell
                  :data-wave="waveDistances.get(pointIndex)"
                  class="block h-3.5 w-full origin-bottom rounded-xs motion-reduce:transition-none"
                  :class="[
                    healthStatusMeta[point.status].cellClass,
                    isActivePoint(point)
                      ? 'brightness-105 shadow-[0_5px_10px_-5px_var(--z-color-shadow)]'
                      : isInteractivePoint(point)
                        ? 'group-hover:brightness-95'
                        : undefined,
                  ]"
                />
              </ZButton>
            </div>
          </div>
        </template>
        <div data-health-timeline-popover class="w-72 overflow-hidden rounded-z-lg">
          <HealthTimelinePointPopover v-if="activePoint" :point="activePoint" />
        </div>
      </ZPopover>
    </template>
  </ZCard>
</template>

<style scoped>
@media (prefers-reduced-motion: no-preference) {
  [data-health-timeline-cell] {
    transition:
      filter 250ms cubic-bezier(0.22, 1, 0.36, 1),
      box-shadow 250ms cubic-bezier(0.22, 1, 0.36, 1),
      transform var(--wave-duration, 500ms) var(--wave-ease, cubic-bezier(0.25, 1, 0.5, 1));
  }

  [data-wave='0'] {
    --wave-duration: 260ms;
    --wave-ease: cubic-bezier(0.333333, 1.483333, 0.666667, 1);
    transform: translateY(-6px) scaleY(1.16);
  }

  [data-wave='1'] {
    --wave-duration: 340ms;
    transform: translateY(-3.25px) scaleY(1.08);
  }

  [data-wave='2'] {
    --wave-duration: 420ms;
    transform: translateY(-1.25px) scaleY(1.03);
  }
}
</style>
