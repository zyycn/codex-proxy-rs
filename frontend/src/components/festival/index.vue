<script setup lang="ts">
import type { Festival } from '@/composables/useFestival'
import { Snowflake } from '@lucide/vue'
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
        width: festival === 'christmas' ? `${16 + (n % 5) * 2}px` : `${2 + n % 5}px`,
        opacity: 0.32 + (n % 6) / 10,
        animationDelay: `${-((n * 7.7) % 19)}s`,
        animationDuration: `${11 + n % 9}s`,
      }"
    >
      <Snowflake v-if="festival === 'christmas'" class="block size-full" />
    </i>
  </span>
</template>

<style scoped>
.ambient {
  height: min(100%, 100dvh);
}

.ambient i {
  position: absolute;
  aspect-ratio: 1;
  animation: fall linear infinite;
}

.ambient[data-festival='christmas'] i {
  --fall-distance: calc(100vh + 32px);
  --turn: 150deg;
  top: -26px;
  color: light-dark(color-mix(in srgb, var(--z-color-primary) 70%, white), white);

  &:nth-child(even) {
    --turn: -120deg;
  }
}

.ambient[data-festival='spring'] {
  --spark: #ffba55;
}

[data-theme='light'] .ambient[data-festival='spring'] {
  --spark: #ec9200;
  opacity: 0.84;
}

.ambient[data-festival='spring'] i {
  top: -10px;
  border-radius: 50%;
  background: var(--spark);
  box-shadow: 0 0 6px var(--spark);

  &:nth-child(3n) {
    filter: blur(1px);
  }
}

.paused i {
  animation-play-state: paused;
}

@keyframes fall {
  0% {
    translate: -18px 0;
    rotate: 0deg;
  }
  52% {
    translate: 22px 54vh;
  }
  100% {
    translate: -12px var(--fall-distance, 105vh);
    rotate: var(--turn, 0deg);
  }
}
</style>
