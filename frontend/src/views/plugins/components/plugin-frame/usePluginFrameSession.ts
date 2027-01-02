import type { ShallowRef } from 'vue'
import type { PluginManagementPage, PluginManagementView } from '@/api'
import type { FrameReplyType } from '@/plugins/frame/bridge-contract'
import { useEventListener } from '@vueuse/core'
import { computed, nextTick, onScopeDispose, shallowRef, watch } from 'vue'
import { t } from '@/i18n'
import { BRIDGE_TARGET, BRIDGE_VERSION, isPluginBridgeRequest, isRecord } from '@/plugins/frame/bridge-contract'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'
import { errorMessage, generateRequestId } from '@/utils/operation'
import { createFrameActions } from './actions'
import { assemblePluginPage, readPluginFrameTheme } from './frame'
import { createFrameHost } from './host'

interface FrameSession {
  channel: string
  session: string
  host: ReturnType<typeof createFrameHost>
  loaded: boolean
}

export function usePluginFrameSession(options: {
  view: () => PluginManagementView
  page: () => PluginManagementPage
  iframe: Readonly<ShallowRef<HTMLIFrameElement | null>>
  viewportHeight: () => number
}) {
  const directory = usePluginViewsStore()
  const srcdoc = shallowRef('')
  const loading = shallowRef(false)
  const loadError = shallowRef('')
  const contentHeight = shallowRef(0)
  const externalLink = shallowRef<URL>()
  const session = shallowRef<FrameSession>()
  let loadController: AbortController | undefined
  let previousViewportHeight = -1

  function disposeSession() {
    loadController?.abort()
    loadController = undefined
    const current = session.value
    session.value = undefined
    externalLink.value = undefined
    srcdoc.value = ''
    contentHeight.value = 0
    previousViewportHeight = -1
    if (!current)
      return
    current.host.dispose()
  }

  async function loadPage() {
    disposeSession()
    loading.value = true
    loadError.value = ''
    const controller = new AbortController()
    loadController = controller
    const view = options.view()
    const page = options.page()
    const channel = generateRequestId()
    const sessionId = generateRequestId()
    try {
      const assets = await directory.loadResources(view, controller.signal)
      if (controller.signal.aborted)
        return
      const html = assemblePluginPage(assets, view, page, channel, sessionId, options.viewportHeight())
      const current: FrameSession = {
        channel,
        session: sessionId,
        host: createFrameHost({
          actions: createFrameActions(view, requestExternalLink),
          post: (...args) => postReply(current, ...args),
        }),
        loaded: false,
      }
      session.value = current
      srcdoc.value = html
    }
    catch (error) {
      if (!controller.signal.aborted) {
        controller.abort()
        loadError.value = errorMessage(error)
      }
    }
    finally {
      if (loadController === controller) {
        loadController = undefined
        loading.value = false
      }
    }
  }

  function handleFrameLoad() {
    const current = session.value
    if (!current)
      return
    if (!current.loaded) {
      current.loaded = true
      pushLayout()
      return
    }
    loadError.value = t('plugins.frame.navigationBlocked')
    disposeSession()
  }

  function postReply(
    current: FrameSession,
    type: FrameReplyType,
    id: number,
    payload?: unknown,
    transfer: Transferable[] = [],
  ) {
    const source = options.iframe.value?.contentWindow
    if (session.value !== current || !source)
      return
    source.postMessage({
      target: BRIDGE_TARGET,
      version: BRIDGE_VERSION,
      channel: current.channel,
      session: current.session,
      type,
      id,
      payload,
    }, '*', transfer)
  }

  function requestExternalLink(value: unknown) {
    if (externalLink.value)
      throw new Error(t('plugins.frame.externalLinkPending'))
    // 短暂激活只能用于限制提示，打开地址仍须管理员在宿主内确认
    if (!navigator.userActivation?.isActive || document.activeElement !== options.iframe.value)
      throw new Error(t('plugins.frame.externalLinkRequiresClick'))
    const url = typeof value === 'string'
      ? URL.parse(value)
      : null
    if (!url || url.protocol !== 'https:' || url.username || url.password)
      throw new Error(t('plugins.frame.invalidExternalLink'))
    externalLink.value = url
  }

  function handleBridgeMessage(event: MessageEvent) {
    const current = session.value
    const source = event.source
    if (
      !current
      || source !== options.iframe.value?.contentWindow
      || event.origin !== 'null'
      || !isPluginBridgeRequest(event.data)
      || event.data.channel !== current.channel
      || event.data.session !== current.session
    ) {
      return
    }
    if (event.data.type === 'resize') {
      const height = isRecord(event.data.payload)
        ? event.data.payload.height
        : undefined
      if (typeof height === 'number' && Number.isSafeInteger(height) && height > 0 && height <= 1_000_000)
        contentHeight.value = height
      return
    }
    current.host.handle(event.data)
  }

  function pushLayout() {
    const height = options.viewportHeight()
    const current = session.value
    const frame = options.iframe.value
    if (!current?.loaded || !frame?.contentWindow)
      return
    if (height === previousViewportHeight)
      return
    previousViewportHeight = height
    frame.contentWindow.postMessage({
      target: BRIDGE_TARGET,
      version: BRIDGE_VERSION,
      channel: current.channel,
      session: current.session,
      type: 'layout',
      payload: { viewportHeight: height },
    }, '*')
  }

  async function pushTheme() {
    await nextTick()
    const current = session.value
    const target = options.iframe.value?.contentWindow
    if (!current || !target)
      return
    target.postMessage({
      target: BRIDGE_TARGET,
      version: BRIDGE_VERSION,
      channel: current.channel,
      session: current.session,
      type: 'theme',
      payload: readPluginFrameTheme(),
    }, '*')
    pushLayout()
  }

  useEventListener('message', handleBridgeMessage)
  onScopeDispose(disposeSession)

  watch(
    [
      () => options.view().target.instanceId,
      () => options.view().target.artifactSha256,
      () => options.view().target.revision,
      () => options.page().id,
    ],
    () => void loadPage(),
    { immediate: true },
  )

  const frameKey = computed(() => session.value?.channel)
  return {
    srcdoc,
    loading,
    loadError,
    contentHeight,
    externalLink,
    frameKey,
    handleFrameLoad,
    pushLayout,
    pushTheme,
  }
}
