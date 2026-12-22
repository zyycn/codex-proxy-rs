<script setup lang="ts">
const props = defineProps<{
  rate: number | null
}>()

const layerEdge = 'M1.25 0 12 5.3 22.75 0v3.55L12 8.85 1.25 3.55Z'

// 每层占三分之一，从底层开始填色。
function layerFill(index: number) {
  return Math.min(1, Math.max(0, (props.rate ?? 0) * 3 - index))
}

function topFace(fill: number) {
  return `M1.25 6.3l${10.75 * fill} ${-5.3 * fill} 10.75 5.3L12 11.6Z`
}
</script>

<template>
  <svg
    aria-hidden="true"
    class="size-3 shrink-0"
    :class="{ 'text-z-text-tertiary': rate == null, 'text-z-orange-on-container': rate === 0 }"
    viewBox="0 0 24 24"
    fill="none"
    stroke-width="2"
    stroke-linecap="round"
    stroke-linejoin="round"
  >
    <path v-if="rate == null" stroke="currentColor" d="M2 7 12 2 22 7 12 12Z M2 12 12 17 22 12 M2 17 12 22 22 17" />
    <g v-else-if="rate === 0" stroke="currentColor">
      <path class="fill-z-orange-container" d="M2 5.65 13 1.6 22 6.1 11 9.85Z" />
      <path d="M2 11.4 12 16.4 22 11.4 M2 17.25 12 22.25 22 17.25" />
    </g>
    <g v-else class="fill-z-blue-container-strong">
      <g v-for="(y, index) in [13.4, 8.1]" :key="y" :transform="`translate(0 ${y})`">
        <path :d="layerEdge" />
        <path :d="layerEdge" fill="currentColor" :style="{ clipPath: `inset(0 ${(1 - layerFill(index)) * 100}% 0 0) fill-box` }" />
      </g>
      <path :d="topFace(1)" />
      <path :d="topFace(layerFill(2))" fill="currentColor" />
    </g>
  </svg>
</template>
