import type { OutboundProxyRecord, TargetProbeResult } from '@/api'
import { computed, ref } from 'vue'
import { MAX_PROXY_BATCH_SIZE, testProxyTargets } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { checkBatchSelection } from '@/utils/batchSelection'
import { errorMessage } from '@/utils/operation'
import { proxyBatchFailure } from '../utils/batch'

export type TargetTestProxy = Pick<OutboundProxyRecord, 'id' | 'name'> & Partial<Pick<OutboundProxyRecord, 'endpoint' | 'detectedLocation' | 'lastTest'>>
export type ProxyTargetTestRow = Pick<TargetTestProxy, 'id' | 'name'> & { result: TargetProbeResult | null, error: string, running: boolean }

export function useProxyTargetTest(onStale: () => void) {
  const request = useRequestState()
  const rows = ref<ProxyTargetTestRow[]>([])

  async function start(proxies: TargetTestProxy[], targetName: string, revision: number) {
    if (request.loading.value || !checkBatchSelection(proxies.length, MAX_PROXY_BATCH_SIZE))
      return
    rows.value = proxies.map(({ id, name }) => ({
      id,
      name,
      result: null,
      error: '',
      running: true,
    }))
    const current = rows.value
    const run = request.start()
    try {
      const results = await testProxyTargets({
        proxyIds: current.map(row => row.id),
        targetName,
        revision,
      }, { silent: true, signal: request.signal })
      if (!request.isCurrent(run))
        return
      for (const [index, row] of current.entries()) {
        const item = results[index]
        if (item?.status === 'succeeded') {
          row.name = item.data.proxyName
          row.result = item.data.result
        }
        else {
          row.error = proxyBatchFailure(item).message
        }
      }
      if (results.some(item => item.status === 'failed' && item.problem?.status === 409))
        onStale()
    }
    catch (cause) {
      if (request.isCurrent(run)) {
        for (const row of current)
          row.error = errorMessage(cause)
      }
    }
    finally {
      for (const row of current)
        row.running = false
      request.finish(run)
    }
  }

  return {
    byProxyId: computed(() => new Map(rows.value.map(row => [row.id, row]))),
    clearResults: () => { rows.value = [] },
    running: request.loading,
    start,
    cancel: request.invalidate,
  }
}
