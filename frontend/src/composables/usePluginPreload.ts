import type { PluginManagementView } from '@/api'
import { useTimeoutFn } from '@vueuse/core'
import { preloadPluginPage } from '@/router/plugin'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'

export function usePluginPreload() {
  const directory = usePluginViewsStore()
  // 快速扫过菜单只预热宿主路由，停留后再准备单个插件的资源。
  const { start, stop } = useTimeoutFn((view: PluginManagementView) => {
    if (directory.pageViews.includes(view))
      directory.prefetchResources(view)
  }, 100, { immediate: false })

  return (view?: PluginManagementView) => {
    if (!view)
      return
    const schedule = () => {
      preloadPluginPage()
      start(view)
    }
    return {
      onPointerenter: schedule,
      onFocusin: schedule,
      onPointerleave: stop,
      onFocusout: stop,
      onClickCapture: stop,
    }
  }
}
