import type { Ref } from 'vue'
import type { OutboundProxyRecord } from '@/api'
import { computed, shallowRef } from 'vue'
import { deleteProxies, MAX_PROXY_BATCH_SIZE } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { deletionRequestFailure, summarizeDeletion } from '@/utils/batchResult'
import { checkBatchSelection } from '@/utils/batchSelection'
import { errorMessage } from '@/utils/operation'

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
    if (request.loading.value || (!proxy && !checkBatchSelection(options.selectedIds.value.size, MAX_PROXY_BATCH_SIZE)))
      return
    const rows = proxy
      ? [proxy]
      : options.selectedRows()
    if (!proxy && (rows.length !== options.selectedIds.value.size || rows.some(row => !options.selectedIds.value.has(row.id)))) {
      ZNotification.warning({
        message: t('proxies.batchTest.proxyMissing'),
      })
      return
    }
    // 跨页勾选沿用用户看到的版本，确认期间列表回读不能替换删除目标
    pendingDelete.value = rows.map(({ id, revision, name, accountCount }) => ({ id, revision, name, accountCount }))
    showDelete.value = true
  }

  async function confirmDelete() {
    const targets = pendingDelete.value
    if (!showDelete.value || !targets.length || request.loading.value)
      return
    const requestId = request.start()
    try {
      const commands = targets.map(({ id, revision }) => ({ id, revision }))
      const results = await deleteProxies(commands, { silent: true, signal: request.signal }).catch(deletionRequestFailure)
      const { deletedCount, deselect, failure, details } = summarizeDeletion(targets.map(row => row.id), results)
      if (!request.isCurrent(requestId))
        return
      const retained = new Set(options.selectedIds.value)
      for (const id of deselect)
        retained.delete(id)
      options.selectedIds.value = retained
      const refreshed = await options.reload()
      if (!request.isCurrent(requestId))
        return
      showDelete.value = false
      const summary = targets.length > 1
        ? t('common.batch.deletionSummary', { deleted: deletedCount, total: targets.length })
        : t('proxies.actions.deleted')
      if (!refreshed)
        details.unshift(failure || summary)
      const notify = failure || !refreshed
        ? ZNotification.warning
        : ZNotification.success
      notify({
        message: notificationMessage(!refreshed
          ? t('proxies.actions.refreshFailed')
          : failure || summary, details),
      })
    }
    catch (error) {
      if (request.isCurrent(requestId)) {
        ZNotification.error({
          message: errorMessage(error),
        })
      }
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
