import type { Ref } from 'vue'
import type { OutboundProxyRecord } from '@/api'
import { chunk } from 'es-toolkit'
import { computed, shallowRef } from 'vue'
import { deleteProxies, MAX_PROXY_BATCH_SIZE } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { proxyBatchFailure, proxyRequestFailure } from '../utils/batch'

type DeleteTarget = Pick<OutboundProxyRecord, 'id' | 'revision' | 'name' | 'accountCount'>

interface ProxyDeletionOptions {
  selectedIds: Ref<Set<string>>
  selectedRows: () => OutboundProxyRecord[]
  reload: () => Promise<boolean>
}

export function useProxyDeletion(options: ProxyDeletionOptions) {
  const request = useRequestState()
  const showDelete = shallowRef(false)
  const pendingDelete = shallowRef<DeleteTarget[]>([])
  const linkedAccounts = computed(() => pendingDelete.value.reduce((sum, proxy) => sum + proxy.accountCount, 0))

  function requestDelete(proxy?: OutboundProxyRecord) {
    if (request.loading.value)
      return
    const rows = proxy
      ? [proxy]
      : options.selectedRows()
    if (!rows.length || (!proxy && rows.length !== options.selectedIds.value.size)) {
      ZNotification.warning({
        message: t('proxies.batchTest.proxyMissing'),
      })
      return
    }
    // 跨页勾选沿用用户看到的版本，确认期间列表回读不能替换删除目标
    pendingDelete.value = rows.map(({ id, revision, name, accountCount }) => ({ id, revision, name, accountCount }))
    showDelete.value = true
  }

  async function removeTargets(targets: DeleteTarget[], signal: AbortSignal | undefined) {
    const removed = new Set<string>()
    let failure = ''
    try {
      for (const group of chunk(targets, MAX_PROXY_BATCH_SIZE)) {
        const commands = group.map(({ id, revision }) => ({ id, revision }))
        const results = await deleteProxies(commands, { silent: true, retry: false, signal })
        if (signal?.aborted)
          break
        let stop = false
        for (const [index, proxy] of group.entries()) {
          const result = results[index]
          if (result?.status === 'succeeded') {
            removed.add(proxy.id)
            continue
          }
          const reason = proxyBatchFailure(result)
          if (!failure || reason.status === 'unknown')
            failure = `${proxy.name}：${reason.message}`
          stop ||= reason.stop
        }
        if (stop)
          break
      }
    }
    catch (error) {
      failure = proxyRequestFailure(error).message
    }
    return { removed, failure }
  }

  async function confirmDelete() {
    const targets = pendingDelete.value
    if (!showDelete.value || !targets.length || request.loading.value)
      return
    const requestId = request.start()
    try {
      const { removed, failure } = await removeTargets(targets, request.signal)
      if (!request.isCurrent(requestId))
        return
      const retained = new Set(options.selectedIds.value)
      for (const id of removed)
        retained.delete(id)
      options.selectedIds.value = retained
      const refreshed = await options.reload()
      if (!request.isCurrent(requestId))
        return
      showDelete.value = false
      const summary = []
      if (targets.length > 1)
        summary.push(t('proxies.actions.deleteSummary', { removed: removed.size, total: targets.length }))
      else if (removed.size)
        summary.push(t('proxies.actions.deleted'))
      if (failure)
        summary.push(failure)
      if (!refreshed)
        summary.push(t('proxies.actions.refreshFailed'))
      const notify = failure || !refreshed
        ? ZNotification.warning
        : ZNotification.success
      notify({
        message: summary.join(' · '),
      })
    }
    finally {
      request.finish(requestId)
    }
  }

  return {
    showDelete,
    pendingDelete,
    linkedAccounts,
    deleting: request.loading,
    requestDelete,
    confirmDelete,
  }
}
