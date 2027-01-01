import type { ProxyBatchItem } from '../utils/batch'
import type { OutboundProxyRecord, ProxyBatchResult } from '@/api'
import type { RequestOptions } from '@/api/request'
import { onScopeDispose, shallowRef } from 'vue'
import { t } from '@/i18n'
import { proxyBatchFailure, proxyRequestFailure } from '../utils/batch'

export type ProxyTestExecutor = (proxies: OutboundProxyRecord[], options: RequestOptions) => Promise<ProxyBatchResult<OutboundProxyRecord>[]>

export function proxyTestItem(proxy: OutboundProxyRecord, result?: ProxyBatchResult<OutboundProxyRecord>): ProxyBatchItem {
  const base = { key: proxy.id, name: proxy.name, endpoint: proxy.endpoint }
  if (result?.status !== 'succeeded' || !result.data.lastTest) {
    return {
      ...base,
      ...proxyBatchFailure(result),
      missing: result?.status === 'failed' && result.httpStatus === 404,
    }
  }
  const test = result.data.lastTest
  return {
    ...base,
    record: result.data,
    status: test.success ? 'succeeded' : 'failed',
    message: test.message || (test.success
      ? t('proxies.batchTest.connectionIsNormal')
      : t('proxies.region.connectionFailed')),
  }
}

export function useProxyBatchTest(test: ProxyTestExecutor) {
  const items = shallowRef<ProxyBatchItem[]>([])
  const running = shallowRef(false)
  let controller: AbortController | undefined

  async function run(proxies: OutboundProxyRecord[]) {
    if (running.value || !proxies.length)
      return
    running.value = true
    controller = new AbortController()
    items.value = proxies.map(({ id, name, endpoint }) => ({
      key: id,
      name,
      endpoint,
      status: 'running',
      message: '',
    }))
    try {
      const results = await test(proxies, { silent: true, signal: controller.signal })
      items.value = proxies.map((proxy, index) => proxyTestItem(proxy, results[index]))
    }
    catch (error) {
      const failure = proxyRequestFailure(error)
      items.value = items.value.map(item => ({
        ...item,
        ...failure,
      }))
    }
    finally {
      running.value = false
      controller = undefined
    }
  }

  const stop = () => controller?.abort()
  onScopeDispose(stop)
  return { items, running, run, stop }
}
