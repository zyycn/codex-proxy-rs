<script setup lang="ts">
const baubles = [
  [39, 24],
  [125, 44],
  [198, 30],
  [266, 13],
  [363, 44],
  [446, 28],
]
</script>

<template>
  <svg class="garland" viewBox="0 0 490 100" fill="none">
    <path d="M-12 0Q91 95 240 2Q368 97 508 -7" stroke="#957551" stroke-width="2" />
    <path d="M-12 0Q91 95 240 2Q368 97 508 -7" stroke="#ffca60" stroke-width="8" stroke-linecap="round" stroke-dasharray=".1 19" class="lights" />
    <g v-for="([x, y], i) in baubles" :key="x" :transform="`translate(${x} ${y})`">
      <path d="M0 -3V18" stroke="#b38b44" />
      <circle r="11" cy="29" :fill="i % 2 ? '#d54048' : '#e3a339'" />
      <path d="M-4 18H4M-11 29H11" stroke="#ffe7ac" stroke-width="3" />
      <circle cx="-4" cy="24" r="2.5" fill="white" opacity=".8" />
    </g>
  </svg>
</template>

<style scoped>
.garland {
  position: absolute;
  top: 0;
  left: 50%;
  width: min(31%, 360px);
  transform: translateX(-50%);
}
@media (prefers-reduced-motion: no-preference) {
  .lights {
    animation: twinkle 3s ease-in-out infinite alternate;
  }
}
@keyframes twinkle {
  from {
    opacity: 0.78;
  }
  to {
    filter: drop-shadow(0 0 5px #ffcf60);
  }
}
</style>
