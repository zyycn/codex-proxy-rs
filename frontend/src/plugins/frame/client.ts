import type { CallMode, FrameAction, PluginBridgeInitial, PluginPageMessageType } from './bridge-contract'
import { actionModes, callLimits, hasControlCharacter, isRecord, MAX_CHUNK_BYTES, STREAM_TIMEOUT_MS } from './bridge-contract'

interface Operation {
  id: number
  mode: CallMode
  timer: number
  resolve: (value: unknown) => void
  reject: (error: Error) => void
  signal?: AbortSignal
  abort: () => void
  controller?: ReadableStreamDefaultController<Uint8Array<ArrayBuffer>>
  sequence: number
  pulled?: () => void
}

function responseInit(payload: Record<string, unknown>) {
  const { status, statusText, headers } = payload
  if (typeof status !== 'number' || !Number.isSafeInteger(status) || status < 200 || status > 599 || typeof statusText !== 'string' || statusText.length > 256 || hasControlCharacter(statusText))
    throw new Error('Invalid response status')
  if (!Array.isArray(headers) || !headers.every(pair => Array.isArray(pair) && pair.length === 2 && pair.every(value => typeof value === 'string')))
    throw new Error('Invalid response headers')
  return {
    status,
    statusText,
    headers: new Headers(headers),
  }
}

// 沙箱只传递已登记的操作和参数。值响应一次交付，流响应由消费者逐块拉取。
export function createFrameClient(
  initial: PluginBridgeInitial,
  nextId: () => number,
  post: (type: PluginPageMessageType, id: number, payload?: unknown, transfer?: Transferable[]) => void,
) {
  const pending = new Map<number, Operation>()
  const counts = { value: 0, stream: 0 }
  let closed = false

  function finish(op: Operation) {
    if (!pending.delete(op.id))
      return false
    counts[op.mode]--
    clearTimeout(op.timer)
    op.signal?.removeEventListener('abort', op.abort)
    op.pulled?.()
    op.pulled = undefined
    return true
  }

  function fail(op: Operation, error: Error, notify = true) {
    if (!finish(op))
      return
    op.controller?.error(error)
    op.reject(error)
    if (notify)
      post('cancel', op.id)
  }

  function abortError(signal?: AbortSignal) {
    return signal?.reason instanceof Error
      ? signal.reason
      : new DOMException('Request canceled', 'AbortError')
  }

  function invoke<T>(action: FrameAction, input: unknown, options: {
    signal?: AbortSignal
    timeoutMs?: number
    transfer?: Transferable[]
  } = {}): Promise<T> {
    const { signal, transfer } = options
    if (closed)
      return Promise.reject(new Error('Plugin page is closed'))
    if (signal !== undefined && !(signal instanceof AbortSignal))
      return Promise.reject(new TypeError('signal must be AbortSignal'))
    if (signal?.aborted)
      return Promise.reject(abortError(signal))
    const mode = actionModes[action]
    if (counts[mode] >= callLimits[mode])
      return Promise.reject(new Error('Plugin concurrency limit reached'))
    const timeout = mode === 'stream'
      ? STREAM_TIMEOUT_MS
      : options.timeoutMs ?? initial.apiTimeoutMs
    const id = nextId()
    return new Promise((resolve, reject) => {
      const op: Operation = {
        id,
        mode,
        signal,
        sequence: 0,
        reject,
        resolve: value => resolve(value as T),
        timer: window.setTimeout(() => fail(op, new Error('Plugin request timed out')), timeout),
        abort: () => fail(op, abortError(signal)),
      }
      pending.set(id, op)
      counts[mode]++
      signal?.addEventListener('abort', op.abort, { once: true })
      try {
        post('call', id, { action, input }, transfer)
      }
      catch (error) {
        finish(op)
        reject(error)
      }
    })
  }

  function openResponse(op: Operation, payload: Record<string, unknown>) {
    if (op.controller || typeof payload.hasBody !== 'boolean')
      throw new Error('Invalid response')
    const init = responseInit(payload)
    if (!payload.hasBody) {
      op.resolve(new Response(null, init))
      finish(op)
      return
    }
    const body = new ReadableStream<Uint8Array<ArrayBuffer>>({
      start(controller) {
        op.controller = controller
      },
      pull() {
        return new Promise<void>((resolve) => {
          op.pulled = resolve
          post('pull', op.id, { pullId: ++op.sequence })
        })
      },
      cancel() {
        if (finish(op))
          post('cancel', op.id)
      },
    }, { highWaterMark: 0 })
    op.resolve(new Response(body, init))
  }

  function handle(message: Record<string, unknown>) {
    const { id, type, payload } = message
    const op = typeof id === 'number'
      ? pending.get(id)
      : undefined
    if (!op)
      return
    if (type === 'error') {
      fail(op, new Error(typeof payload === 'string'
        ? payload
        : 'Plugin request failed'), false)
      return
    }
    if (type === 'result' && op.mode === 'value') {
      finish(op)
      op.resolve(payload)
      return
    }
    try {
      if (op.mode !== 'stream' || !isRecord(payload))
        throw new Error('Invalid response protocol')
      if (type === 'response') {
        openResponse(op, payload)
        return
      }
      if (!op.controller || !op.pulled || payload.pullId !== op.sequence)
        throw new Error('Invalid stream sequence')
      if (type === 'complete') {
        op.controller.close()
        finish(op)
        return
      }
      const body = payload.body
      if (type !== 'chunk' || !(body instanceof ArrayBuffer) || body.byteLength === 0 || body.byteLength > MAX_CHUNK_BYTES)
        throw new Error('Invalid response chunk')
      op.controller.enqueue(new Uint8Array(body))
      op.pulled()
      op.pulled = undefined
    }
    catch (error) {
      fail(op, error instanceof Error
        ? error
        : new Error('Invalid response protocol'))
    }
  }

  return {
    invoke,
    handle,
    dispose() {
      closed = true
      for (const op of pending.values())
        fail(op, new Error('Plugin page is closed'))
    },
  }
}
