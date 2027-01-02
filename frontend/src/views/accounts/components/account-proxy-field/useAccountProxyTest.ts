import type { OutboundProxyRecord, OutboundProxyTest } from '@/api'
import { computed, shallowRef, watch } from 'vue'
import { probeProxy, testProxy } from '@/api'
import { problemMessage } from '@/api/request'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'

export function useAccountProxyTest(options: {
  target: () => OutboundProxyRecord | 'deployment' | null
  accountId: () => string | undefined
  onTested: (proxy: OutboundProxyRecord) => void
  onConflict: () => Promise<void>
}) {
  const request = useRequestState(cause => ZNotification.error({
    message: errorMessage(cause),
  }))
  const result = shallowRef<OutboundProxyTest | null>(null)
  const defaultResult = shallowRef<OutboundProxyTest | null>(null)
  const targetId = computed(() => {
    const target = options.target()
    return typeof target === 'object'
      ? target?.id
      : target
  })

  watch([targetId, options.accountId], ([, accountId], [, previousAccountId]) => {
    request.invalidate()
    result.value = null
    if (accountId !== previousAccountId)
      defaultResult.value = null
    request.error.value = ''
  }, { flush: 'sync' })

  async function test() {
    const target = options.target()
    if (!target || request.loading.value)
      return
    const requestId = request.start()
    result.value = null
    const requestOptions = { signal: request.signal, silent: true }
    try {
      if (target === 'deployment') {
        const response = await probeProxy({ proxyUrl: '', useDeploymentProxy: true, detectLocation: false }, requestOptions)
        if (request.isCurrent(requestId)) {
          result.value = response
          defaultResult.value = response
        }
      }
      else {
        const [response] = await testProxy([
          { id: target.id, revision: target.revision, detectLocation: false },
        ], requestOptions)
        if (!request.isCurrent(requestId))
          return
        if (response?.status !== 'succeeded') {
          if (response?.status === 'failed' && response.problem?.status === 409)
            await options.onConflict()
          throw new Error(response?.status === 'failed'
            ? problemMessage(response.problem)
            : t('accounts.proxy.testIncomplete'))
        }
        options.onTested(response.data)
        result.value = response.data.lastTest
      }
      if (result.value && !result.value.success) {
        ZNotification.error({
          message: notificationMessage(t('proxies.actions.testFailed'), [result.value.message]),
        })
      }
    }
    catch (error) {
      request.fail(requestId, error)
    }
    finally {
      request.finish(requestId)
    }
  }

  return {
    result,
    defaultResult,
    testing: request.loading,
    test,
  }
}
