<script setup lang="ts">
import type { Festival } from '@/composables/useFestival'
import { useDocumentVisibility, usePreferredReducedMotion } from '@vueuse/core'
import { defineAsyncComponent } from 'vue'

defineProps<{
  festival: Festival
}>()
const emit = defineEmits<{ ready: [] }>()

const Christmas = defineAsyncComponent(() => import('./Christmas.vue'))
const SpringFestival = defineAsyncComponent(() => import('./SpringFestival.vue'))
const visibility = useDocumentVisibility()
const motion = usePreferredReducedMotion()
</script>

<template>
  <span
    class="festival ambient pointer-events-none absolute inset-0 block select-none"
    :class="{ paused: visibility !== 'visible' }"
    :data-festival="festival"
    aria-hidden="true"
  >
    <component
      :is="festival === 'christmas' ? Christmas : SpringFestival"
      @vue:mounted="emit('ready')"
    />
    <span v-if="motion !== 'reduce'" class="dust absolute inset-0 overflow-hidden">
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
  </span>
</template>

<style scoped>
.ambient {
  z-index: -1;
  overflow: hidden;
  height: min(100%, 100dvh);
}

@media (width < 1200px) {
  .ambient :deep(svg) {
    max-height: 18px;
  }
}

.ambient .dust {
  --flake: light-dark(color-mix(in srgb, var(--z-color-primary) 46%, white), white);
  opacity: 0.56;
}

.ambient[data-festival='spring'] .dust {
  --flake: #ffba55;
}

.dust i {
  position: absolute;
  top: -10px;
  aspect-ratio: 1;
  border-radius: 50%;
  background: var(--flake);
  box-shadow: 0 0 6px var(--flake);
  animation: fall linear infinite;
}

.dust i:nth-child(3n) {
  filter: blur(1px);
}

.paused :deep(*) {
  animation-play-state: paused !important;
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
