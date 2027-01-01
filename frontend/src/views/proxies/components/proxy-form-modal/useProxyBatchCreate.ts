import type { ProxyTestExecutor } from '../../composables/useProxyBatchTest'
import type { ProxyBatchItem } from '../../utils/batch'
import { computed, onScopeDispose, ref, shallowRef } from 'vue'
import { createProxy } from '@/api'
import { t } from '@/i18n'
import { proxyTestItem, useProxyBatchTest } from '../../composables/useProxyBatchTest'
import { proxyBatchFailure, proxyRequestFailure } from '../../utils/batch'
import { MAX_BATCH_INPUT_BYTES, parseProxyBatch, proxyBatchInputError } from './batchInput'

interface CreateItem extends ProxyBatchItem {
  input: string
  proxyUrl: string
}

export function useProxyBatchCreate(options: { test: ProxyTestExecutor, reload: () => Promise<unknown> }) {
  const text = shallowRef('')
  const prefix = shallowRef(t('proxies.batchCreate.proxy'))
  const protocol = shallowRef('http')
  const items = ref<CreateItem[]>([])
  const busy = shallowRef(false)
  let controller: AbortController | undefined
  const testingRequested = shallowRef(false)
  const tests = useProxyBatchTest(options.test)
  const parsed = computed(() => text.value.length > MAX_BATCH_INPUT_BYTES
    ? []
    : parseProxyBatch(text.value, prefix.value, protocol.value))
  const inputError = computed(() => proxyBatchInputError(text.value, parsed.value.length))
  const created = computed(() => items.value.flatMap(item => item.record
    ? [item.record]
    : []))
  const canEditFailures = computed(() => items.value.some(item => !item.record && item.status !== 'unknown' && Boolean(item.input)))
  let disposed = false

  function stop() {
    controller?.abort()
    tests.stop()
  }

  function clear() {
    if (busy.value)
      return
    text.value = ''
    prefix.value = t('proxies.batchCreate.proxy')
    protocol.value = 'http'
    items.value = []
    testingRequested.value = false
    tests.items.value = []
  }

  function editFailures() {
    if (busy.value)
      return
    text.value = items.value.filter(item => !item.record && item.status !== 'unknown').map(item => item.input).filter(Boolean).join('\n')
    items.value = []
    testingRequested.value = false
    tests.items.value = []
  }

  async function submit(testAfterCreate: boolean) {
    if (busy.value || disposed || inputError.value || !parsed.value.some(row => !row.error))
      return
    items.value = parsed.value.map(row => ({
      key: String(row.line),
      name: row.name,
      endpoint: row.endpoint,
      input: row.raw,
      proxyUrl: row.proxyUrl,
      status: row.error ? 'failed' : 'running',
      message: row.error,
    }))
    // 开始后只保留逐行输入，成功项立即清除认证，避免原始文本保留另一份明文
    text.value = ''
    busy.value = true
    testingRequested.value = testAfterCreate
    const targets = items.value.filter(item => item.status === 'running')
    controller = new AbortController()
    try {
      const commands = targets.map(({ name, proxyUrl }) => ({
        name,
        proxyUrl,
        autoLocation: false,
        location: null,
      }))
      const results = await createProxy(commands, {
        params: { testAfterCreate },
        signal: controller.signal,
        silent: true,
      })
      const probes: ProxyBatchItem[] = []
      for (const [index, item] of targets.entries()) {
        const result = results[index]
        if (result?.status === 'succeeded') {
          const { record, test } = result.data
          item.record = record
          item.endpoint = record.endpoint
          item.status = 'succeeded'
          item.message = t('proxies.batchTest.addedStatus')
          item.input = ''
          item.proxyUrl = ''
          if (testAfterCreate)
            probes.push(proxyTestItem(record, test))
        }
        else {
          const failure = proxyBatchFailure(result)
          item.status = failure.status
          item.message = failure.status === 'conflict'
            ? t('proxies.batchCreate.conflict')
            : failure.message
        }
      }
      tests.items.value = probes
    }
    catch (error) {
      const failure = proxyRequestFailure(error)
      for (const item of targets) {
        if (item.status === 'running')
          Object.assign(item, failure)
      }
    }
    finally {
      controller = undefined
      busy.value = false
      if (!disposed)
        await options.reload()
    }
  }

  async function testCreated() {
    if (busy.value || disposed || !created.value.length)
      return
    busy.value = true
    testingRequested.value = true
    try {
      await tests.run(created.value)
    }
    finally {
      busy.value = false
      if (!disposed)
        await options.reload()
    }
  }

  onScopeDispose(() => {
    disposed = true
    stop()
    text.value = ''
    for (const item of items.value) {
      item.input = ''
      item.proxyUrl = ''
    }
  })

  return {
    text,
    prefix,
    protocol,
    items,
    busy,
    testingRequested,
    tests,
    parsed,
    inputError,
    created,
    canEditFailures,
    submit,
    testCreated,
    stop,
    clear,
    editFailures,
  }
}
