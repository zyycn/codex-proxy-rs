import type { Ref } from 'vue'
import type { ProxyTestExecutor } from './useProxyBatchTest'
import type { OutboundProxyRecord } from '@/api'
import { MAX_PROXY_BATCH_SIZE } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { checkBatchSelection } from '@/utils/batchSelection'
import { summarizeProxyTests } from '../utils/batch'
import { useProxyBatchTest } from './useProxyBatchTest'

export function useProxyBatchTesting(options: {
  selectedIds: Ref<Set<string>>
  selectedRows: () => OutboundProxyRecord[]
  test: ProxyTestExecutor
  reload: () => Promise<unknown>
}) {
  const request = useRequestState()
  const tests = useProxyBatchTest(options.test)

  async function start() {
    const ids = options.selectedIds.value
    if (request.loading.value || !checkBatchSelection(ids.size, MAX_PROXY_BATCH_SIZE))
      return
    const targets = options.selectedRows()
    if (targets.length !== ids.size || targets.some(row => !ids.has(row.id))) {
      ZNotification.warning({
        message: t('proxies.batchTest.proxyMissing'),
      })
      return
    }
    const requestId = request.start()
    try {
      await tests.run(targets)
      if (!request.isCurrent(requestId))
        return
      await options.reload()
      if (!request.isCurrent(requestId))
        return
      const items = tests.items.value
      const { succeeded, locationPending } = summarizeProxyTests(items)
      const details: string[] = []
      for (const item of items) {
        if (item.status !== 'succeeded') {
          details.push(`${item.name} · ${item.message}`)
          continue
        }
        const location = item.record?.lastTest?.location
        if (location?.status === 'failed')
          details.push(`${item.name} · ${location.message}`)
        else if (location?.status === 'conflict')
          details.push(`${item.name} · ${t('proxies.editor.timeZoneMismatch')}`)
      }
      const summary = items.some(item => item.status === 'unknown')
        ? t('proxies.batchTest.resultUnknown')
        : succeeded === items.length && locationPending
          ? t('proxies.batchTest.locationPending', { locationPending })
          : t('proxies.batchTest.connectionSummary', { succeeded, total: items.length })
      const notify = succeeded < items.length || locationPending
        ? ZNotification.warning
        : ZNotification.success
      notify({
        message: notificationMessage(summary, details),
      })
    }
    catch (cause) {
      request.fail(requestId, cause)
      if (request.isCurrent(requestId) && request.error.value)
        ZNotification.error({ message: request.error.value })
    }
    finally {
      request.finish(requestId)
    }
  }

  return { busy: request.loading, start }
}
