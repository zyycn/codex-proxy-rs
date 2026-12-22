<script setup lang="ts">
import type { Festival } from '@/composables/useFestival'
import { usePreferredReducedMotion } from '@vueuse/core'
import { shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import AppBrandMark from '@/components/AppBrandMark.vue'

defineProps<{ festival?: Festival }>()
const { t } = useI18n({ useScope: 'global' })
const motion = usePreferredReducedMotion()
const burst = shallowRef(0)
</script>

<template>
  <span
    class="brand relative block select-none"
    :class="{ festival }"
    :data-festival="festival"
  >
    <AppBrandMark class="block size-full" />
    <svg v-if="festival === 'christmas'" class="pointer-events-none absolute -top-2 -left-3.75 w-9 -rotate-45 drop-shadow-sm" aria-hidden="true" viewBox="0 0 50 36">
      <path fill="#d82b42" d="M12 27C12 9 18 3 27 2c10-1 17 8 18 25Z" />
      <path fill="#ff5661" d="M9 28C8 13 18 0 28 2c5 1 9 7 10 12-8-6-12-5-16 0-3 4-6 9-7 14Z" />
      <rect x="14" y="21" width="34" height="10" rx="5" fill="#e1ecf4" />
      <rect x="14" y="20" width="34" height="8" rx="4" fill="#fff" />
      <circle class="pom" cx="10" cy="28" r="6" fill="#fff" />
    </svg>
    <svg v-else-if="festival === 'spring'" class="pointer-events-none absolute -top-2.75 -left-2.5 w-8.5 -rotate-45 drop-shadow-sm" aria-hidden="true" viewBox="0 0 80 56">
      <path fill="#bf1628" d="M6 48Q5 10 40 9T74 48Q40 44 6 48" />
      <path fill="#ef3327" d="M8 40Q8 8 40 8T72 40Z" />
      <g v-for="side in [1, -1]" :key="side" :transform="side < 0 ? 'translate(80) scale(-1 1)' : undefined">
        <path fill="#ef3327" d="M9 31Q0 27 1 14Q8 4 19 15Z" />
        <path fill="#ffc149" d="M8 25Q4 22 5 16Q9 12 14 18Z" />
        <circle cx="23" cy="33" r="15" fill="#ffc149" />
        <circle cx="23" cy="33" r="12.6" fill="#bf1628" />
        <path fill="#fff9ed" d="M4 35Q3 22 11 20Q11 12 19 14Q25 10 29 17Q38 17 37 29C27 19 15 12 4 35" />
        <g class="lion-eye">
          <circle cx="23" cy="33" r="10.2" fill="white" />
          <circle cx="24" cy="34" r="7.5" fill="#231c26" />
          <circle cx="21.5" cy="31" r="2.7" fill="white" />
        </g>
        <path fill="#fff9ed" d="M4 43Q6 39 12 41Q23 51 40 41V50Q35 55 28 51Q21 56 16 52Q9 57 6 51Q0 50 4 43" />
      </g>
      <circle cx="40" cy="6" r="5.5" fill="#ef3327" />
      <circle cx="40" cy="15" r="8" fill="#ffc149" />
      <circle cx="40" cy="15" r="4.4" fill="#ef3327" />
      <circle cx="40" cy="15" r="2.4" fill="#fff9ed" />
      <path fill="#ffc149" d="M29 44Q29 32 40 34Q51 32 51 44L40 49Z" />
      <path fill="#ef3327" d="M27 43Q29 36 40 39Q51 36 53 43Q53 49 45 47L40 50L35 47Q27 49 27 43" />
      <path fill="#821223" d="M31 44Q33 39 38 44Q34 43 31 44M49 44Q47 39 42 44Q46 43 49 44" />
    </svg>
    <button
      v-if="festival && motion !== 'reduce'"
      type="button"
      class="pointer-events-auto absolute inset-0 cursor-pointer rounded-z border-0 bg-transparent p-0 outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
      :aria-label="t('appearance.festival.play')"
      @click="burst++"
    >
      <span v-if="burst" :key="burst" aria-hidden="true" class="absolute inset-0" @animationend.once="burst = 0">
        <i v-for="n in 14" :key="n" class="spark" :style="{ '--angle': `${n * 137}deg`, '--distance': `${31 + n % 5 * 6}px` }" />
      </span>
    </button>
  </span>
</template>

<style scoped>
.brand {
  --spark: #ffe49b;
}

.brand[data-festival='spring'] {
  --spark: #ffba55;
}

@media (prefers-reduced-motion: no-preference) {
  .brand:is(:hover, :has(:focus-visible)) {
    :is(.lion-eye, .pom) {
      transform-box: fill-box;
      transform-origin: center;
      animation-duration: 260ms;
      animation-timing-function: ease-in-out;
    }

    .lion-eye {
      animation-name: lion-blink;
    }

    .pom {
      animation-name: pom-bounce;
    }
  }
}

@keyframes pom-bounce {
  40% {
    transform: translate(-2px, -5px) scale(1.14);
  }
  75% {
    transform: translateY(1.5px) scale(0.94);
  }
}

@keyframes lion-blink {
  45%,
  55% {
    transform: scaleY(0.08);
  }
}

.spark {
  position: absolute;
  left: 50%;
  top: 50%;
  width: 6px;
  aspect-ratio: 1;
  background: var(--spark);
  clip-path: polygon(50% 0, 65% 36%, 100% 50%, 65% 64%, 50% 100%, 35% 64%, 0 50%, 35% 36%);
  animation: sparkle 950ms ease-out both;
}

.spark:nth-child(odd) {
  background: light-dark(var(--z-color-primary), white);
}

@keyframes sparkle {
  from {
    transform: rotate(var(--angle)) translateY(-14px) scale(0.1);
  }
  40% {
    opacity: 1;
  }
  to {
    opacity: 0;
    transform: rotate(var(--angle)) translateY(var(--distance)) scale(1.6);
  }
}
</style>
