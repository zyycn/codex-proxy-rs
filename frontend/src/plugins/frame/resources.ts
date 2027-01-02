import type { PluginAssets } from './assets'
import type { PluginManagementView } from '@/api'
import { getPluginResources } from '@/api'
import { t } from '@/i18n'

// 按改写后实际保留的文本计量。单个制品的原始资源上限为 8 MiB，转成 data URL 后会增大。
const MAX_CACHE_CHARS = 16 * 1024 * 1024
const MAX_CACHE_ENTRIES = 8

function resourceKey(view: PluginManagementView) {
  const { instanceId, artifactSha256, revision } = view.target
  return JSON.stringify([
    instanceId,
    artifactSha256,
    revision,
    view.resources,
  ])
}

interface Preload {
  key: string
  controller: AbortController
  ready: Promise<PluginAssets>
}

// 由扩展目录持有，随登录代际清空。缓存不持有 iframe、桥接通道或任何业务请求。
export function createPluginResources() {
  const cache = new Map<string, PluginAssets>()
  let active = new Set<string>()
  let preload: Preload | undefined

  function retain(views: PluginManagementView[]) {
    active = new Set(views.map(resourceKey))
    for (const key of cache.keys()) {
      if (!active.has(key))
        cache.delete(key)
    }
    if (preload && !active.has(preload.key)) {
      preload.controller.abort()
      preload = undefined
    }
  }

  function remember(key: string, assets: PluginAssets) {
    cache.delete(key)
    if (!active.has(key) || assets.size > MAX_CACHE_CHARS)
      return
    let size = assets.size
    for (const item of cache.values())
      size += item.size
    for (const [oldest, item] of cache) {
      if (cache.size < MAX_CACHE_ENTRIES && size <= MAX_CACHE_CHARS)
        break
      cache.delete(oldest)
      size -= item.size
    }
    cache.set(key, assets)
  }

  async function fetchAssets(view: PluginManagementView, signal: AbortSignal, cached?: PluginAssets | Promise<PluginAssets | undefined>) {
    const { checkResources, prepareAssets } = await import('./assets')
    signal.throwIfAborted()
    if (!Number.isSafeInteger(view.target.revision) || view.target.revision < 1)
      throw new Error(t('plugins.frame.invalidVersion'))
    checkResources(view.resources)
    const paths = view.resources.map(item => item.path)
    const read = (validateOnly: boolean) => getPluginResources(view.target, paths, { signal, silent: true, validateOnly })
    // 预取尚未完成时并行复验，打开页面必须经过一次新的授权。
    let items = await read(!!cached)
    signal.throwIfAborted()
    if (items === undefined && cached) {
      const prepared = await cached
      signal.throwIfAborted()
      if (prepared)
        return prepared
      // 只有预取失败且复验通过时才重新读取静态资源，复验失败直接交给页面。
      items = await read(false)
      signal.throwIfAborted()
    }
    if (!items)
      throw new Error(t('plugins.frame.pageChanged'))
    return prepareAssets(view.resources, items)
  }

  function prefetchResources(view: PluginManagementView) {
    const key = resourceKey(view)
    if (!active.has(key) || cache.has(key) || preload?.key === key)
      return
    // 同时只预取最后一个明确聚焦的目标，不预取其他插件。
    preload?.controller.abort()
    const controller = new AbortController()
    const ready = fetchAssets(view, controller.signal)
    preload = { key, controller, ready }
    void ready.then((assets) => {
      if (preload?.controller === controller)
        remember(key, assets)
    }).catch(() => {
      // 预取失败不影响当前页面，实际打开时走正常的鉴权与错误处理。
    }).finally(() => {
      if (preload?.controller === controller)
        preload = undefined
    })
  }

  async function loadResources(view: PluginManagementView, signal: AbortSignal) {
    const key = resourceKey(view)
    const pending = preload?.key === key
      ? preload
      : undefined
    if (pending)
      preload = undefined
    const cancel = () => pending?.controller.abort()
    signal.addEventListener('abort', cancel, { once: true })
    try {
      const assets = await fetchAssets(view, signal, pending?.ready.catch(() => undefined) ?? cache.get(key))
      signal.throwIfAborted()
      remember(key, assets)
      return assets
    }
    catch (error) {
      cancel()
      if (!signal.aborted)
        cache.delete(key)
      throw error
    }
    finally {
      signal.removeEventListener('abort', cancel)
    }
  }

  return { retain, loadResources, prefetchResources }
}
