import type { Ref } from 'vue'
import type { InstalledPlugin } from '../utils/catalog'
import type { PluginCatalogStatus } from '@/api'
import { useDocumentVisibility, useTimeoutFn } from '@vueuse/core'
import { isEqual } from 'es-toolkit'
import { computed, onScopeDispose, shallowRef, watch } from 'vue'
import { getPluginCatalog, getPluginRuntime } from '@/api'
import { usePagedQuery } from '@/composables/usePagedQuery'
import { useRequestState } from '@/composables/useRequestState'
import { providerRemovalBlocked } from '../utils/actions'

export function usePluginCatalog(
  selected: Ref<InstalledPlugin | null>,
  showDetail: Ref<boolean>,
  refreshRelated: () => Promise<void>,
  refreshExtensions: () => Promise<void>,
) {
  const search = shallowRef('')
  const status = shallowRef<PluginCatalogStatus | 'all'>('all')
  const pendingCount = shallowRef(0)
  const runtime = useRequestState()
  let configRevision = 0
  const query = usePagedQuery({
    tableId: 'plugins',
    initialPageSize: 20,
    load: (pagination, options) => {
      runtime.invalidate()
      return getPluginCatalog({
        ...pagination,
        search: search.value.trim() || undefined,
        status: status.value === 'all'
          ? undefined
          : status.value,
      }, options)
    },
    onSuccess(result) {
      configRevision = result.configRevision
      pendingCount.value = result.pendingCount
    },
  })
  const pagination = computed(() => ({
    currentPage: query.page.value,
    pageSize: query.pageSize.value,
    total: query.total.value,
  }))
  const searchDelay = useTimeoutFn(query.reloadFromStart, 300, { immediate: false })
  watch(() => search.value.trim(), () => searchDelay.start())
  watch(status, () => {
    searchDelay.stop()
    void query.reloadFromStart()
  })

  const visibility = useDocumentVisibility()
  const shouldPoll = computed(() => visibility.value === 'visible' && !query.loading.value
    && (pendingCount.value > 0 || (showDetail.value && selected.value?.configurations.some(instance =>
      instance.enabled || providerRemovalBlocked(instance),
    ))))
  const timer = useTimeoutFn(poll, 3000, { immediate: false })
  let disposed = false
  onScopeDispose(() => {
    disposed = true
  })
  watch(shouldPoll, (enabled) => {
    timer.stop()
    runtime.invalidate()
    if (enabled)
      timer.start()
  })
  watch(visibility, (value) => {
    if (value === 'visible' && shouldPoll.value)
      void poll()
  })

  async function poll() {
    timer.stop()
    const id = runtime.start(true)
    try {
      const result = await getPluginRuntime({ signal: runtime.signal, silent: true, retry: false })
      if (!runtime.isCurrent(id))
        return
      if (configRevision !== result.configRevision) {
        await Promise.all([
          query.execute({ silent: true }),
          refreshRelated(),
        ])
        return
      }
      const changed = query.items.value.some(({ current }) => {
        if (!current)
          return false
        const next = result.instances[current.id]
        return !next || next.status !== current.runtime.status || !isEqual(next.failure, current.runtime.failure)
      })
      const plugin = selected.value
      let publicationChanged = false
      if (plugin && showDetail.value) {
        const configurations = plugin.configurations.map((instance) => {
          const next = result.instances[instance.id]
          if (!next)
            return instance
          publicationChanged ||= next.actualRevision !== instance.runtime.actualRevision
            || next.actualArtifactSha256 !== instance.runtime.actualArtifactSha256 || next.status !== instance.runtime.status
          return {
            ...instance,
            runtime: next,
            running: next.status === 'running',
            publishedRevision: result.publishedRevision,
          }
        })
        selected.value = { ...plugin, configurations }
      }
      // 状态变化可能移入或移出筛选结果，仍由服务端确定当前页
      if (changed || publicationChanged || pendingCount.value !== result.pendingCount) {
        await Promise.all([
          query.execute({ silent: true }),
          refreshExtensions(),
        ])
      }
    }
    catch (error) {
      runtime.fail(id, error, true)
    }
    finally {
      runtime.finish(id)
      if (!disposed && shouldPoll.value)
        timer.start()
    }
  }

  return {
    search,
    status,
    items: query.items,
    pagination,
    loading: query.loading,
    changePage: (page: number) => query.execute({ page }),
    changeSize: (pageSize: number) => query.execute({ page: 1, pageSize }),
    refresh: (background = false, silent = false) => query.execute({ background, silent }),
  }
}
