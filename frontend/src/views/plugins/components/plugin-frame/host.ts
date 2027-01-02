import type { FrameActions } from './actions'
import type { CallMode, FrameAction, FrameReplyType, PluginBridgeMessage } from '@/plugins/frame/bridge-contract'
import { t } from '@/i18n'
import { actionModes, callLimits, hasControlCharacter, isRecord, MAX_CHUNK_BYTES, STREAM_IDLE_MS, STREAM_TIMEOUT_MS } from '@/plugins/frame/bridge-contract'
import { errorMessage } from '@/utils/operation'

interface Call {
  id: number
  mode: CallMode
  controller: AbortController
  reader?: ReadableStreamDefaultReader<Uint8Array>
  remaining?: Uint8Array
  sequence: number
  reading: boolean
  deadline?: ReturnType<typeof setTimeout>
  idle?: ReturnType<typeof setTimeout>
}

// 一个 iframe 会话共用一组调用编号。只有当前调用可回写结果，取消或销毁会同时中止读取和网络请求。
export function createFrameHost(options: {
  actions: FrameActions
  post: (type: FrameReplyType, id: number, payload?: unknown, transfer?: Transferable[]) => void
}) {
  const calls = new Map<number, Call>()
  const counts = { value: 0, stream: 0 }

  function finish(call: Call) {
    if (calls.get(call.id) !== call)
      return false
    calls.delete(call.id)
    counts[call.mode]--
    clearTimeout(call.deadline)
    clearTimeout(call.idle)
    return true
  }

  function cancel(call: Call, error?: string) {
    if (!finish(call))
      return
    call.controller.abort()
    const reader = call.reader
    if (reader)
      void reader.cancel().finally(() => reader.releaseLock()).catch(() => undefined)
    if (error)
      options.post('error', call.id, error)
  }

  function waitForPull(call: Call) {
    call.idle = setTimeout(() => cancel(call, t('plugins.frame.streamIdle')), STREAM_IDLE_MS)
  }

  async function invoke(id: number, payload: unknown) {
    if (!isRecord(payload) || typeof payload.action !== 'string' || !Object.hasOwn(actionModes, payload.action)) {
      options.post('error', id, t('plugins.frame.unregisteredRequest'))
      return
    }
    const action = payload.action as FrameAction
    const mode = actionModes[action]
    if (calls.has(id)) {
      options.post('error', id, t('plugins.frame.duplicateRequest'))
      return
    }
    if (counts[mode] >= callLimits[mode]) {
      options.post('error', id, t('plugins.frame.concurrencyLimit'))
      return
    }
    const call: Call = {
      id,
      mode,
      sequence: 0,
      reading: false,
      controller: new AbortController(),
    }
    calls.set(id, call)
    counts[mode]++
    if (mode === 'stream')
      call.deadline = setTimeout(() => cancel(call, t('plugins.frame.streamTimeout')), STREAM_TIMEOUT_MS)
    try {
      const result = await options.actions[action](payload.input, call.controller.signal)
      if (calls.get(id) !== call) {
        if (result instanceof Response)
          void result.body?.cancel().catch(() => undefined)
        return
      }
      if (!(result instanceof Response)) {
        options.post('result', id, result.value, result.transfer)
        finish(call)
        return
      }
      call.reader = result.body?.getReader()
      options.post('response', id, {
        status: result.status,
        statusText: result.statusText.length <= 256 && !hasControlCharacter(result.statusText)
          ? result.statusText
          : '',
        headers: Array.from(result.headers.entries()),
        hasBody: !!call.reader,
      })
      if (call.reader)
        waitForPull(call)
      else
        finish(call)
    }
    catch (error) {
      cancel(call, errorMessage(error))
    }
  }

  async function pull(call: Call, payload: unknown) {
    const pullId = isRecord(payload)
      ? payload.pullId
      : undefined
    if (!call.reader || typeof pullId !== 'number' || !Number.isSafeInteger(pullId) || pullId < 1) {
      cancel(call, t('plugins.frame.invalidPullId'))
      return
    }
    if (call.reading) {
      if (pullId !== call.sequence)
        cancel(call, t('plugins.frame.concurrentPull'))
      return
    }
    if (pullId !== call.sequence + 1) {
      cancel(call, t('plugins.frame.stalePullId'))
      return
    }
    clearTimeout(call.idle)
    call.reading = true
    call.sequence = pullId
    try {
      while (!call.remaining?.byteLength) {
        const result = await call.reader.read()
        if (calls.get(call.id) !== call)
          return
        if (result.done) {
          call.reader.releaseLock()
          finish(call)
          options.post('complete', call.id, { pullId })
          return
        }
        call.remaining = result.value
      }
      // 只转移当前块的精确区间，不能把余下字节或共享底层缓冲区交给沙箱。
      const body = call.remaining.slice(0, MAX_CHUNK_BYTES).buffer
      call.remaining = call.remaining.byteLength > MAX_CHUNK_BYTES
        ? call.remaining.subarray(MAX_CHUNK_BYTES)
        : undefined
      options.post('chunk', call.id, { pullId, body }, [body])
      waitForPull(call)
    }
    catch (error) {
      cancel(call, errorMessage(error, t('plugins.frame.streamReadFailed')))
    }
    finally {
      call.reading = false
    }
  }

  return {
    handle({ type, id, payload }: PluginBridgeMessage) {
      if (type === 'call') {
        void invoke(id, payload)
        return
      }
      const call = calls.get(id)
      if (!call)
        return
      if (type === 'cancel')
        cancel(call)
      else if (type === 'pull')
        void pull(call, payload)
    },
    dispose() {
      for (const call of calls.values())
        cancel(call)
    },
  }
}
