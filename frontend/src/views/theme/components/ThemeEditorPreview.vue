<script setup lang="ts">
import type { ThemeEditorPreview } from '@codex-proxy/ui/theme-editor'
import type { Festival } from '@/composables/useFestival'
import { computed, defineAsyncComponent } from 'vue'
import FestivalScene from '@/components/festival/index.vue'
import { provideThemeColorTokens } from '@/composables/useThemeColor'
import ThemePreviewError from './ThemePreviewError.vue'

const props = defineProps<{
  festival?: Festival
  scene: ThemeEditorPreview
  variables: Record<string, string>
}>()
const emit = defineEmits<{ loaded: [] }>()

provideThemeColorTokens(computed(() => props.variables))

const ThemeDashboardPreview = defineAsyncComponent({
  loader: async () => {
    const component = await import('./ThemeDashboardPreview.vue')
    emit('loaded')
    return component
  },
  errorComponent: ThemePreviewError,
  timeout: 30000,
})
const ThemeComponentPreview = defineAsyncComponent({
  loader: async () => {
    const component = await import('./ThemeComponentPreview.vue')
    emit('loaded')
    return component
  },
  errorComponent: ThemePreviewError,
  timeout: 30000,
})
</script>

<template>
  <FestivalScene v-if="festival" :festival="festival" />
  <ThemeDashboardPreview v-if="scene === 'page'" />
  <ThemeComponentPreview v-else />
</template>
