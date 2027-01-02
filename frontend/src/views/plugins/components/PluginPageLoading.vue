<script setup lang="ts">
import { Box } from '@lucide/vue'
import { useTimeout } from '@vueuse/core'
import { useI18n } from 'vue-i18n'

const showIcon = useTimeout(120)
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="grid min-h-0 flex-1 place-items-center px-6 py-8" role="status" :aria-label="t('plugins.page.loadingPage')">
    <span v-if="showIcon" class="plugin-loading-icon inline-flex size-16 items-center justify-center text-z-text-secondary" aria-hidden="true">
      <Box :size="40" :stroke-width="1.5" />
    </span>
  </div>
</template>

<style scoped>
@media (prefers-reduced-motion: no-preference) {
  .plugin-loading-icon {
    animation: plugin-float 800ms infinite alternate;
  }
}

@keyframes plugin-float {
  0% {
    transform: translateY(0);
    animation-timing-function: cubic-bezier(0.333333, 0, 0.666667, 0.333333);
  }

  50% {
    transform: translateY(-2.5px);
    animation-timing-function: cubic-bezier(0.333333, 0.666667, 0.666667, 1);
  }

  100% {
    transform: translateY(-5px);
  }
}
</style>
