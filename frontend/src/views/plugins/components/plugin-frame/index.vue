<script setup lang="ts">
import type { PluginManagementPage, PluginManagementView } from '@/api'

import { ZEmpty } from '@codex-proxy/ui'
import { Blocks } from '@lucide/vue'
import { useEventListener, useResizeObserver } from '@vueuse/core'
import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useThemeStore } from '@/stores/modules/theme'
import PluginPageLoading from '../PluginPageLoading.vue'
import PluginExternalLinkDialog from './PluginExternalLinkDialog.vue'
import { usePluginFrameSession } from './usePluginFrameSession'

const props = defineProps<{
  view: PluginManagementView
  page: PluginManagementPage
}>()
const emit = defineEmits<{ ready: [] }>()

const { t } = useI18n({ useScope: 'global' })
const themeStore = useThemeStore()
const containerRef = useTemplateRef<HTMLDivElement>('container')
const iframeRef = useTemplateRef<HTMLIFrameElement>('iframe')
const viewportHeight = shallowRef(0)
const { srcdoc, loading, loadError, contentHeight, externalLink, frameKey, handleFrameLoad, pushLayout, pushTheme } = usePluginFrameSession({
  view: () => props.view,
  page: () => props.page,
  iframe: iframeRef,
  viewportHeight: readViewportHeight,
})
const frameReady = computed(() => contentHeight.value > 0)
const busy = computed(() => loading.value || (!frameReady.value && !loadError.value))

watch(busy, (pending) => {
  if (!pending)
    emit('ready')
}, { flush: 'post' })

function readViewportHeight() {
  const container = containerRef.value
  if (!container)
    return 0

  // 在 iframe 创建前预留可用空间，计算不依赖插件内容高度。
  let top = container.getBoundingClientRect().top
  let bottomPadding = 0
  for (let parent = container.parentElement; parent; parent = parent.parentElement) {
    top += parent.scrollTop
    bottomPadding += Number.parseFloat(getComputedStyle(parent).paddingBottom) || 0
  }
  viewportHeight.value = Math.max(0, Math.floor(document.documentElement.clientHeight - top - bottomPadding))
  return viewportHeight.value
}

useResizeObserver(containerRef, pushLayout)
useEventListener('resize', pushLayout)
watch(
  () => [themeStore.effectiveTheme, themeStore.themeRevision],
  () => void pushTheme(),
)
// 过渡快照期间浏览器会延后绘制。插入 iframe 时同步量一次布局，避免子页在 0×0 的视口里首测。
watch([containerRef, iframeRef], pushLayout, { flush: 'post' })
</script>

<template>
  <div ref="container" class="relative isolate flex min-w-0 w-full" :style="{ minHeight: `${viewportHeight}px` }" :aria-busy="busy">
    <ZEmpty
      v-if="loadError"
      class="min-h-0 flex-1 content-center"
      role="alert"
      :icon="Blocks"
      :title="t('plugins.pluginPageIsUnavailable')"
      :description="loadError"
    />
    <div v-else-if="busy" class="absolute inset-0 z-10 flex bg-z-bg-layout">
      <PluginPageLoading />
    </div>
    <!-- eslint-disable-next-line vue-a11y/iframe-has-title -- 嵌入页由 aria-label 命名，避免原生悬停提示 -->
    <iframe
      v-if="srcdoc && !loadError"
      ref="iframe"
      :key="frameKey"
      :srcdoc="srcdoc"
      :aria-label="`${view.name}：${page.title}`"
      class="block w-full border-0 bg-transparent"
      :style="{ height: `${Math.max(viewportHeight, contentHeight)}px` }"
      :inert="!frameReady"
      :aria-hidden="!frameReady"
      sandbox="allow-scripts"
      referrerpolicy="no-referrer"
      @load="handleFrameLoad"
    />
    <PluginExternalLinkDialog v-if="externalLink" :link="externalLink" @closed="externalLink = undefined" />
  </div>
</template>
