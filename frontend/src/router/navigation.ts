import type { RouteLocationNormalized, RouteLocationRaw, Router } from 'vue-router'
import { computed, shallowReadonly, shallowRef } from 'vue'
import { isNavigationFailure, NavigationFailureType, START_LOCATION } from 'vue-router'
import { t } from '@/i18n'
import { notification } from '@/plugins/notification'

const pageLoadError = /Failed to fetch dynamically imported module|Importing a module script failed|error loading dynamically imported module|Unable to preload CSS/i

interface NetworkConnection {
  saveData?: boolean
  effectiveType?: string
}

type RouteLoader = () => Promise<unknown>
const prefetched = new WeakSet<RouteLoader>()

export function setupNavigation(router: Router) {
  const pendingRoute = shallowRef<RouteLocationNormalized | null>(null)
  const isNavigating = computed(() => pendingRoute.value !== null)

  router.beforeEach((to, from) => {
    if (from !== START_LOCATION && to.fullPath !== from.fullPath)
      pendingRoute.value = to
  })

  router.afterEach((_to, _from, failure) => {
    // 被新导航取代时，旧导航不能清除新目标
    if (!isNavigationFailure(failure, NavigationFailureType.cancelled))
      pendingRoute.value = null
  })

  router.onError((error) => {
    pendingRoute.value = null
    if (error instanceof Error && pageLoadError.test(error.message)) {
      notification.error({
        message: t('navigation.pageLoadFailed'),
      })
    }
  })

  function prefetchRoute(target: RouteLocationRaw): void {
    for (const record of router.resolve(target).matched) {
      // 路由表里的函数都是懒加载入口，已解析的组件是对象
      const load = record.components?.default as RouteLoader | undefined
      if (typeof load !== 'function' || prefetched.has(load))
        continue

      prefetched.add(load)
      Promise.resolve(load()).catch(() => prefetched.delete(load))
    }
  }

  function scheduleRoutePrefetch(targets: readonly RouteLocationRaw[]): () => void {
    const { connection } = navigator as Navigator & { connection?: NetworkConnection }
    if (connection?.saveData || connection?.effectiveType === '2g' || connection?.effectiveType === 'slow-2g')
      return () => {}

    // 一次只排一个任务，卸载时只需取消当前等待的回调
    let index = 0
    const timer = window.setTimeout(scheduleNext, 1200)
    let cancel = () => window.clearTimeout(timer)

    function scheduleNext() {
      const target = targets[index++]
      if (target === undefined)
        return

      const run = () => {
        prefetchRoute(target)
        scheduleNext()
      }
      if (typeof window.requestIdleCallback === 'function') {
        const id = window.requestIdleCallback(run)
        cancel = () => window.cancelIdleCallback(id)
      }
      else {
        const id = window.setTimeout(run, 200)
        cancel = () => window.clearTimeout(id)
      }
    }

    return () => cancel()
  }

  return {
    isNavigating,
    pendingRoute: shallowReadonly(pendingRoute),
    prefetchRoute,
    scheduleRoutePrefetch,
  }
}
