import type { NavigationGuard } from 'vue-router'
import type { PluginManagementPage, PluginManagementView } from '@/api'

export const PLUGIN_PAGE_LOADING_DELAY = 120

// 守卫通过后只保留上一帧画面。新页面照常挂载，正文就绪或轮到加载提示时直接切换。
export const preparePluginNavigation: NavigationGuard = (to, from) => {
  from.meta.revealPluginPage?.()
  if (to.name !== 'plugin-page' || from.meta.role !== 'admin' || to.path === from.path)
    return
  if (!document.startViewTransition || document.hidden || document.activeViewTransition)
    return

  return new Promise<void>((proceed) => {
    const transition = document.startViewTransition(() => new Promise<void>((reveal) => {
      const timer = window.setTimeout(finish, PLUGIN_PAGE_LOADING_DELAY)
      function finish() {
        window.clearTimeout(timer)
        delete to.meta.revealPluginPage
        transition.skipTransition()
        reveal()
      }
      to.meta.revealPluginPage = finish
      proceed()
    }))
    // 只用浏览器快照跨过空帧，主动跳过动画时 ready 会被拒绝。
    void transition.ready.catch(() => {})
  })
}

export function loadPluginPage() {
  return import('@/views/plugins/page/index.vue')
}

export function preloadPluginPage() {
  void loadPluginPage().catch(() => {
    // 路由加载失败由正式导航处理。
  })
}

export function pluginPageLocation(
  view: PluginManagementView,
  page: PluginManagementPage,
) {
  return {
    name: 'plugin-page',
    params: {
      instanceId: view.target.instanceId,
      pageId: page.id,
    },
  }
}

export function shortPluginInstanceId(instanceId: string) {
  return instanceId.length > 12
    ? `${instanceId.slice(0, 7)}…${instanceId.slice(-4)}`
    : instanceId
}
