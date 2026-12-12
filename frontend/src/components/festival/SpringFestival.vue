<script setup lang="ts">
import { useId } from 'vue'

const id = useId()
const flowers = [
  [8, 66],
  [35, 57],
  [78, 35],
  [122, 62],
  [151, 48],
  [180, 44],
  [189, 24],
  [286, 35],
  [311, 16],
  [349, 17],
  [370, 35],
  [403, 22],
  [451, 18],
]
</script>

<template>
  <svg class="bough" viewBox="0 0 490 132" fill="none">
    <defs>
      <g :id="`${id}-flower`">
        <ellipse v-for="n in 5" :key="n" :transform="`rotate(${n * 72})`" cy="-5" rx="4.7" ry="6" fill="currentColor" />
        <circle r="3" fill="#ffc46d" />
      </g>
      <g :id="`${id}-lantern`">
        <path d="M0 -66V69" stroke="#b17235" stroke-width="2" />
        <path d="M0 24V65" stroke="#c63131" stroke-width="6" />
        <path d="M-3 52V68M3 52V68M0 53V72" stroke="#f3643d" stroke-width="1.5" />
        <circle cy="44" r="4" fill="#ffbe43" />
        <ellipse rx="40" ry="31" fill="#bd2329" />
        <ellipse rx="30" ry="31" fill="#ef3c28" stroke="#ffb749" />
        <ellipse rx="15" ry="31" fill="#ff6536" stroke="#ffbc5b" />
        <rect v-for="y in [-33, 27]" :key="y" x="-17" :y="y" width="34" height="7" rx="2" fill="#ffd069" />
        <path d="M-16 -34H16M-16 34H16" stroke="#9e3323" stroke-width="3" />
      </g>
    </defs>
    <path d="M-5 -6 31 18 87 31 128 14 196 31 246 14 319 24 369 -6H0Z" fill="var(--ink)" />
    <path d="M0 33 73 29 121 55 185 45 222 14M19 64 82 27M296 16 353 11 386 34 455 16 480 19" stroke="var(--ink)" stroke-width="4" stroke-linecap="round" />
    <use v-for="([x, y], i) in flowers" :key="x" :href="`#${id}-flower`" :transform="`translate(${x} ${y}) scale(${i % 2 ? .7 : .95})`" :color="i % 3 ? '#ed6764' : '#ffb6a0'" />
    <g transform="translate(74 72) scale(.82)"><use :href="`#${id}-lantern`" class="lantern" /></g>
    <g transform="translate(241 65)"><use :href="`#${id}-lantern`" class="lantern second" /></g>
    <g transform="translate(339 55) scale(.65)"><use :href="`#${id}-lantern`" class="lantern" /></g>
  </svg>
</template>

<style scoped>
.bough {
  --ink: light-dark(#81343a, #57222f);
  position: absolute;
  top: 0;
  left: 50%;
  transform: translateX(-50%);
  width: min(25%, 290px);
  overflow: visible;
}
@media (prefers-reduced-motion: no-preference) {
  .lantern {
    transform-origin: 0 -50px;
    animation: sway 4.8s ease-in-out alternate infinite;
  }
  .second {
    animation-delay: -2.7s;
  }
}
@keyframes sway {
  from {
    transform: rotate(-5deg);
  }
  to {
    transform: rotate(6deg);
  }
}
</style>
