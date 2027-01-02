import type { PluginBridgeInitial, PluginCallbackTicket, PluginHostBridge, PluginModelRequest, PluginPageMessageType, RouteReply, RouteRequest } from './bridge-contract'
import { hasControlCharacter, isRecord, MAX_BODY_BYTES, MAX_JSON_BYTES, MAX_QUERY_BYTES } from './bridge-contract'
import { createFrameClient } from './client'

export default function installPluginBridge(initial: PluginBridgeInitial) {
  // 在插件可修改 DOM 前固定资源地址，删除标签也不会影响 resourceUrl。
  const urls = new Map<string, string>()
  for (const [path, entry] of Object.entries(initial.resourceUrls)) {
    if (typeof entry === 'string') {
      urls.set(path, entry)
      continue
    }
    const element = document.head.children.item(entry)
    const url = element?.getAttribute(element.tagName === 'SCRIPT'
      ? 'src'
      : 'href')
    if (url?.startsWith('data:'))
      urls.set(path, url)
  }
  let sequence = 0
  let resizeObserver: ResizeObserver | undefined
  let resizeFrame = 0
  let previousHeight = 0
  let disposed = false
  let currentTheme = initial.theme.name
  const themePrefix = document.querySelector<HTMLMetaElement>('meta[name="codex-proxy-ui-theme-prefix"]')?.content ?? 'z'
  function applyLayout(height: unknown) {
    if (typeof height === 'number' && Number.isSafeInteger(height) && height >= 0) {
      document.documentElement.style.setProperty('--plugin-viewport-height', `${height}px`)
    }
  }

  function applyTheme(theme: unknown) {
    if (!isRecord(theme) || (theme.name !== 'light' && theme.name !== 'dark') || !theme.tokens || typeof theme.tokens !== 'object')
      return
    const root = document.documentElement
    root.dataset.theme = theme.name
    root.style.colorScheme = theme.name
    for (const [name, value] of Object.entries(theme.tokens)) {
      if (/^[a-z][a-z0-9-]*$/.test(name) && typeof value === 'string')
        root.style.setProperty(`--${themePrefix}-${name}`, value)
    }
    currentTheme = theme.name
    window.dispatchEvent(new CustomEvent('codex-proxy-themechange', {
      detail: { theme: currentTheme },
    }))
  }

  async function bodyBytes(body: unknown): Promise<ArrayBuffer> {
    if (body == null)
      return new ArrayBuffer(0)
    if (typeof body === 'string')
      return new TextEncoder().encode(body).buffer
    if (body instanceof ArrayBuffer)
      return body.slice(0)
    if (ArrayBuffer.isView(body))
      return new Uint8Array(body.buffer, body.byteOffset, body.byteLength).slice().buffer
    throw new TypeError('Request body must be a string, ArrayBuffer, or TypedArray')
  }

  function nextRequestId() {
    sequence += 1
    if (!Number.isSafeInteger(sequence))
      throw new RangeError('Plugin page request IDs exhausted')
    return sequence
  }

  function post(type: PluginPageMessageType, id: number, payload?: unknown, transfer: Transferable[] = []) {
    parent.postMessage({
      target: initial.target,
      version: initial.version,
      channel: initial.channel,
      session: initial.session,
      type,
      id,
      payload,
    }, initial.parentOrigin, transfer)
  }

  const client = createFrameClient(initial, nextRequestId, post)

  function reportContentHeight() {
    // 不读 documentElement.scrollHeight，避免当前 iframe 高度阻止内容收缩。
    const height = Math.max(1, Math.ceil(document.body.getBoundingClientRect().height))
    if (height === previousHeight)
      return
    previousHeight = height
    post('resize', nextRequestId(), { height })
  }

  async function observeContentHeight() {
    // load 后先触发布局，让实际使用的字体进入加载集合，再等待字体与布局就绪。
    document.body.getBoundingClientRect()
    await document.fonts.ready
    if (disposed)
      return
    // 首次上报不依赖渲染回调，后台或视口外的 iframe 也能完成初始化。
    reportContentHeight()
    resizeObserver = new ResizeObserver(() => {
      if (resizeFrame)
        return
      resizeFrame = requestAnimationFrame(() => {
        resizeFrame = 0
        reportContentHeight()
      })
    })
    resizeObserver.observe(document.body, { box: 'border-box' })
  }

  window.addEventListener('load', observeContentHeight, { once: true })

  async function request(input: RouteRequest) {
    if (!input || typeof input !== 'object')
      throw new TypeError('Invalid plugin management request')
    const method = String(input.method || '').toUpperCase()
    const path = String(input.path || '')
    const query = input.query == null
      ? ''
      : String(input.query)
    const contentType = input.contentType == null
      ? undefined
      : String(input.contentType)
    if (new TextEncoder().encode(query).byteLength > MAX_QUERY_BYTES || query.includes('#') || query.startsWith('?'))
      throw new TypeError('Invalid plugin management query parameters')
    const body = await bodyBytes(input.body)
    if (body.byteLength > MAX_BODY_BYTES)
      throw new TypeError('Plugin management request body exceeds 1 MiB')
    return client.invoke<RouteReply>('request', {
      method,
      path,
      query,
      contentType,
      body,
    }, {
      signal: input.signal,
      timeoutMs: initial.routeTimeoutMs,
      transfer: [body],
    })
  }

  async function responses(input: PluginModelRequest) {
    if (!input || !isRecord(input.body))
      throw new TypeError('Responses request body must be a JSON object')
    const { clientKeyId, signal } = input
    if (typeof clientKeyId !== 'string' || !clientKeyId || clientKeyId !== clientKeyId.trim() || clientKeyId.length > 128 || hasControlCharacter(clientKeyId))
      throw new TypeError('clientKeyId is invalid')
    const body = JSON.stringify(input.body)
    if (typeof body !== 'string' || new TextEncoder().encode(body).byteLength > MAX_JSON_BYTES)
      throw new TypeError('Invalid JSON body or body exceeds 8 MiB')
    return client.invoke<Response>('models.responses', { clientKeyId, body }, { signal })
  }

  function callbackTicket(input: { path: string, ttlSeconds: number }) {
    if (!input || typeof input !== 'object')
      return Promise.reject(new TypeError('Invalid plugin callback ticket request'))
    return client.invoke<PluginCallbackTicket>('callback-ticket', {
      path: String(input.path || ''),
      ttlSeconds: Number(input.ttlSeconds),
    })
  }

  document.addEventListener('click', (event) => {
    if (event.defaultPrevented || !(event.target instanceof Element))
      return
    const submitter = event.target.closest('button, input')
    if (!(submitter instanceof HTMLButtonElement || submitter instanceof HTMLInputElement))
      return
    const type = submitter.type.toLowerCase()
    if (type !== 'submit' && type !== 'image')
      return
    const form = submitter.form
    if (!form)
      return
    // 等插件已有的点击监听器先处理。沙箱禁止原生提交，只派发页内事件
    const submit = (click: MouseEvent) => {
      if (click !== event || click.defaultPrevented)
        return
      click.preventDefault()
      if (!form.isConnected || submitter.form !== form || submitter.disabled)
        return
      if (!form.noValidate && !submitter.formNoValidate && !form.reportValidity())
        return
      form.dispatchEvent(new SubmitEvent('submit', { bubbles: true, cancelable: true, submitter }))
    }
    window.addEventListener('click', submit)
    // 即使插件中途停止冒泡，也要清理本次监听器
    setTimeout(() => window.removeEventListener('click', submit))
  })

  window.addEventListener('message', (event) => {
    if (event.source !== parent || event.origin !== initial.parentOrigin)
      return
    const message: unknown = event.data
    if (!isRecord(message) || message.target !== initial.target || message.version !== initial.version || message.channel !== initial.channel || message.session !== initial.session)
      return
    if (message.type === 'theme') {
      applyTheme(message.payload)
      return
    }
    if (message.type === 'layout') {
      applyLayout(isRecord(message.payload)
        ? message.payload.viewportHeight
        : undefined)
      return
    }
    client.handle(message)
  })

  window.addEventListener('pagehide', () => {
    disposed = true
    resizeObserver?.disconnect()
    cancelAnimationFrame(resizeFrame)
    client.dispose()
  }, { once: true })

  const api: PluginHostBridge = {
    version: initial.version,
    plugin: Object.freeze(initial.plugin),
    page: Object.freeze(initial.page),
    get theme() { return currentTheme },
    request,
    callbackTicket,
    openExternal: url => client.invoke<void>('open-external', url),
    models: Object.freeze({ responses }),
    resourceUrl(path: string) {
      const value = urls.get(String(path))
      if (!value)
        throw new Error('Resource is unregistered or cannot be loaded as a page subresource')
      return value
    },
  }
  Object.defineProperty(window, 'codexProxyPlugin', {
    value: Object.freeze(api),
    configurable: false,
    writable: false,
  })
  applyTheme(initial.theme)
  applyLayout(initial.viewportHeight)
}
