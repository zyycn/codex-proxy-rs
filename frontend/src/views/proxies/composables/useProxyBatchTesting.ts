import type { Ref } from 'vue'
import type { ProxyTestExecutor } from './useProxyBatchTest'
import type { OutboundProxyRecord } from '@/api'
import { MAX_PROXY_BATCH_SIZE } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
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
      const { succeeded, locationPending } = summarizeProxyTests(tests.items.value)
      const incomplete = tests.items.value.length - succeeded
      const missing = tests.items.value.filter(item => item.missing).length
      const summary = [
        t('proxies.batchTest.batchTestCompletedConnected', { succeeded }),
      ]
      if (incomplete)
        summary.push(t('proxies.batchTest.unsuccessful', { count: incomplete }))
      if (locationPending)
        summary.push(t('proxies.batchTest.locationsPending', { locationPending }))
      if (missing)
        summary.push(t('proxies.batchTest.proxiesNoLongerAvailable', { missing }))
      const firstFailure = tests.items.value.find(item => item.status !== 'succeeded' && item.status !== 'skipped')
      if (firstFailure)
        summary.push(`${firstFailure.name}：${firstFailure.message}`)
      const notify = incomplete || locationPending || missing
        ? ZNotification.warning
        : ZNotification.success
      notify({
        message: summary.join('，'),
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
