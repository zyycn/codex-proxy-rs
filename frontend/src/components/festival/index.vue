<script setup lang="ts">
import type { Festival } from '@/composables/useFestival'
import { useDocumentVisibility, usePreferredReducedMotion } from '@vueuse/core'

defineProps<{
  festival: Festival
}>()

const visibility = useDocumentVisibility()
const motion = usePreferredReducedMotion()
</script>

<template>
  <span
    v-if="motion !== 'reduce'"
    class="festival ambient pointer-events-none absolute inset-0 -z-1 block overflow-hidden opacity-56 select-none"
    :class="{ paused: visibility !== 'visible' }"
    :data-festival="festival"
    aria-hidden="true"
  >
    <i
      v-for="n in 16"
      :key="n"
      :style="{
        left: `${(n * 61.8) % 100}%`,
        width: `${2 + n % 5}px`,
        opacity: 0.32 + (n % 6) / 10,
        animationDelay: `${-((n * 7.7) % 19)}s`,
        animationDuration: `${11 + n % 9}s`,
      }"
    />
  </span>
</template>

<style scoped>
.ambient {
  --flake: light-dark(color-mix(in srgb, var(--z-color-primary) 46%, white), white);
  height: min(100%, 100dvh);
}

.ambient[data-festival='spring'] {
  --flake: #ffba55;
}

.ambient i {
  position: absolute;
  top: -10px;
  aspect-ratio: 1;
  border-radius: 50%;
  background: var(--flake);
  box-shadow: 0 0 6px var(--flake);
  animation: fall linear infinite;
}

.ambient i:nth-child(3n) {
  filter: blur(1px);
}

.paused i {
  animation-play-state: paused;
}

@keyframes fall {
  0% {
    transform: translate3d(-18px, 0, 0);
  }
  52% {
    transform: translate3d(22px, 54vh, 0);
  }
  100% {
    transform: translate3d(-12px, 105vh, 0);
  }
}
</style>
