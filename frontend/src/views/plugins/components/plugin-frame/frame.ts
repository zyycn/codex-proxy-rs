import type { PluginManagementPage, PluginManagementView } from '@/api'
import type { PluginAssets } from '@/plugins/frame/assets'
import type { PluginBridgeInitial, PluginFrameTheme } from '@/plugins/frame/bridge-contract'
import { getThemeVarName, themeTokenNames } from '@codex-proxy/ui/theme'
import bridgeSource from 'virtual:plugin-bridge-source'
import { PLUGIN_MANAGEMENT_TIMEOUT_MS } from '@/api'
import { API_TIMEOUT_MS } from '@/api/constants'
import { t } from '@/i18n'
import { contentType, resolveResourceReference, rewriteCss, validateDeclaredPath } from '@/plugins/frame/assets'
import { BRIDGE_TARGET, BRIDGE_VERSION, hasControlCharacter } from '@/plugins/frame/bridge-contract'

const FRAME_CSP = [
  'default-src \'none\'',
  'script-src \'unsafe-inline\' data:',
  'style-src \'unsafe-inline\' data:',
  'img-src data:',
  'font-src data:',
  'media-src data:',
  'connect-src \'none\'',
  'worker-src \'none\'',
  'child-src \'none\'',
  'frame-src \'none\'',
  'object-src \'none\'',
  'manifest-src \'none\'',
  'base-uri \'none\'',
  'form-action \'none\'',
].join('; ')

const JAVASCRIPT_CONTENT_TYPES = new Set([
  'application/ecmascript',
  'application/javascript',
  'text/ecmascript',
  'text/javascript',
])

export function assemblePluginPage(
  assets: PluginAssets,
  view: PluginManagementView,
  page: PluginManagementPage,
  channel: string,
  session: string,
  viewportHeight: number,
) {
  validateDeclaredPath(page.entry)
  if (!view.pages.some(candidate => candidate.id === page.id && candidate.entry === page.entry))
    throw new Error(t('plugins.frame.pageChanged'))
  const entry = assets.entries.get(page.entry)
  if (entry === undefined)
    throw new Error(t('plugins.frame.invalidEntryPoint'))

  const document = new DOMParser().parseFromString(entry, 'text/html')
  rewriteDocument(document, page.entry, assets.resources, (path) => {
    const url = assets.urls.get(path)
    if (!url)
      throw new Error(t('plugins.frame.htmlSubresource'))
    return url
  })
  injectFrameBoundary(document, references => createBridgeScript({
    view,
    page,
    channel,
    session,
    parentOrigin: window.location.origin,
    theme: readPluginFrameTheme(),
    viewportHeight,
    resourceUrls: Object.fromEntries(Array.from(assets.urls, ([path, url]) => [path, references.get(url) ?? url])),
  }))
  return `<!doctype html>\n${document.documentElement.outerHTML}`
}

export function readPluginFrameTheme(): PluginFrameTheme {
  const root = document.documentElement
  const computed = getComputedStyle(root)
  const tokens: Record<string, string> = {}
  for (const token of themeTokenNames) {
    const value = safeThemeValue(computed.getPropertyValue(getThemeVarName(token)))
    if (value)
      tokens[token] = value
  }
  const font = safeThemeValue(computed.getPropertyValue('--font-sans')) || safeThemeValue(computed.fontFamily)
  const fontCode = safeThemeValue(computed.getPropertyValue('--font-mono'))
  if (font)
    tokens['font-family'] = font
  if (fontCode)
    tokens['font-family-code'] = fontCode
  return {
    name: root.dataset.theme === 'dark'
      ? 'dark'
      : 'light',
    tokens,
  }
}

function rewriteDocument(
  document: Document,
  entryPath: string,
  resources: PluginAssets['resources'],
  ensureResourceUrl: (path: string) => string,
) {
  const unsupported = document.querySelector('base, iframe, frame, frameset, object, embed, portal, template')
  if (unsupported) {
    throw new Error(t('plugins.frame.unsupportedElement', {
      value: unsupported.tagName.toLowerCase(),
    }))
  }
  if ([
    ...document.querySelectorAll('meta[http-equiv]'),
  ].some(meta => meta.getAttribute('http-equiv')?.toLowerCase() === 'refresh')) {
    throw new Error(t('plugins.frame.redirectForbidden'))
  }

  // 先检查原始属性，避免在写入资源后遍历整段 Base64 文本。
  for (const element of document.querySelectorAll<HTMLElement>('*')) {
    for (const attribute of [...element.attributes]) {
      const name = attribute.name.toLowerCase()
      if (name === 'href' || name === 'xlink:href') {
        if (element.tagName === 'LINK')
          continue
        if (attribute.value.startsWith('#'))
          continue
        throw new Error(t('plugins.frame.externalNavigation'))
      }
      if ([
        'action',
        'formaction',
        'ping',
        'background',
      ].includes(name) && attribute.value) {
        throw new Error(t('plugins.frame.pluginPageDoesNotSupportUrls', { name }))
      }
      if (
        name !== 'style'
        && /\burl\s*\(/iu.test(attribute.value)
        && !/^url\(\s*#[\w.-]+\s*\)$/iu.test(attribute.value.trim())
      ) {
        throw new Error(t('plugins.frame.externalAttribute', { name }))
      }
    }
  }

  for (const script of document.querySelectorAll('script')) {
    if (script.getAttribute('type')?.trim().toLowerCase() === 'module')
      throw new Error(t('plugins.frame.moduleScriptUnsupported'))
    const source = script.getAttribute('src')
    if (!source)
      continue
    const path = resolveResourceReference(entryPath, source, resources)
    if (!JAVASCRIPT_CONTENT_TYPES.has(contentType(resources.get(path)?.contentType ?? '')))
      throw new Error(t('plugins.frame.invalidPluginScriptAssetType', { path }))
    script.setAttribute('src', ensureResourceUrl(path))
  }

  for (const link of document.querySelectorAll('link[href]')) {
    const rel = new Set((link.getAttribute('rel') ?? '').toLowerCase().split(/\s+/u).filter(Boolean))
    if (![...rel].every(value => value === 'stylesheet' || value === 'icon') || rel.size === 0)
      throw new Error(t('plugins.frame.unsupportedLink'))
    const path = resolveResourceReference(entryPath, link.getAttribute('href') ?? '', resources)
    const mime = contentType(resources.get(path)?.contentType ?? '')
    if (rel.has('stylesheet') && mime !== 'text/css')
      throw new Error(t('plugins.frame.invalidStylesheet', { path }))
    if (rel.has('icon') && !mime.startsWith('image/'))
      throw new Error(t('plugins.frame.invalidPluginIconAssetType', { path }))
    link.setAttribute('href', ensureResourceUrl(path))
  }

  const supportedSourceElements = new Set([
    'AUDIO',
    'IMG',
    'SCRIPT',
    'SOURCE',
    'TRACK',
    'VIDEO',
  ])
  for (const element of document.querySelectorAll<HTMLElement>('[src]')) {
    if (element.tagName === 'SCRIPT')
      continue
    if (!supportedSourceElements.has(element.tagName)) {
      throw new Error(t('plugins.frame.unsupportedSrc', {
        value: element.tagName.toLowerCase(),
      }))
    }
    const path = resolveResourceReference(entryPath, element.getAttribute('src') ?? '', resources)
    if (element.tagName === 'IMG' && !contentType(resources.get(path)?.contentType ?? '').startsWith('image/'))
      throw new Error(t('plugins.frame.invalidPluginImageAssetType', { path }))
    element.setAttribute('src', ensureResourceUrl(path))
  }

  for (const element of document.querySelectorAll<HTMLElement>('[poster]')) {
    const path = resolveResourceReference(entryPath, element.getAttribute('poster') ?? '', resources)
    if (!contentType(resources.get(path)?.contentType ?? '').startsWith('image/'))
      throw new Error(t('plugins.frame.invalidPluginPosterAssetType', { path }))
    element.setAttribute('poster', ensureResourceUrl(path))
  }

  for (const element of document.querySelectorAll<HTMLElement>('[srcset]')) {
    const rewritten = (element.getAttribute('srcset') ?? '').split(',').map((candidate) => {
      const [reference, ...descriptor] = candidate.trim().split(/\s+/u)
      if (!reference)
        throw new Error(t('plugins.frame.emptySrcset'))
      const path = resolveResourceReference(entryPath, reference, resources)
      return [
        ensureResourceUrl(path),
        ...descriptor,
      ].join(' ')
    }).join(', ')
    element.setAttribute('srcset', rewritten)
  }

  for (const style of document.querySelectorAll('style'))
    style.textContent = rewriteCss(style.textContent ?? '', entryPath, resources, ensureResourceUrl)
  for (const element of document.querySelectorAll<HTMLElement>('[style]'))
    element.setAttribute('style', rewriteCss(element.getAttribute('style') ?? '', entryPath, resources, ensureResourceUrl, false))
}

function injectFrameBoundary(document: Document, bridgeScript: (references: Map<string, number>) => string) {
  const head = document.head || document.documentElement.insertBefore(document.createElement('head'), document.body)
  const policy = document.createElement('meta')
  policy.setAttribute('http-equiv', 'Content-Security-Policy')
  policy.setAttribute('content', FRAME_CSP)
  const referrer = document.createElement('meta')
  referrer.setAttribute('name', 'referrer')
  referrer.setAttribute('content', 'no-referrer')
  const bridge = document.createElement('script')
  const layout = document.createElement('style')
  // 宿主统一提供最小高度与整页滚动；flow-root 包含子元素外边距与浮动。
  layout.textContent = `
    html { overflow: hidden; }
    body { margin: 0; display: flow-root; box-sizing: border-box; min-height: var(--plugin-viewport-height, 0px); }
  `
  head.append(layout)
  // 桥接先于页面脚本执行，命名空间元数据必须在桥接之前解析
  const themePrefix = document.querySelector('meta[name="codex-proxy-ui-theme-prefix"]')
  if (themePrefix)
    head.prepend(themePrefix)
  head.prepend(referrer)
  head.prepend(policy)

  // 入口常见的 defer 脚本和样式已携带完整 data URL。桥在首段可执行内容之前
  // 同步读取这些地址，避免在初始化 JSON 中再内嵌一份资源。
  const references = new Map<string, number>()
  let index = 0
  for (const element of head.children) {
    if (element.getAttributeNames().some(name => name.startsWith('on')))
      break
    if (element.tagName === 'SCRIPT') {
      const type = element.getAttribute('type')?.trim().toLowerCase()
      const src = element.getAttribute('src')
      if (!src || !element.hasAttribute('defer') || element.hasAttribute('async') || (type && !JAVASCRIPT_CONTENT_TYPES.has(type)))
        break
      references.set(src, index)
    }
    else if (element.tagName === 'LINK' && element.hasAttribute('href')) {
      references.set(element.getAttribute('href')!, index)
    }
    else if (element.tagName !== 'META' && element.tagName !== 'TITLE') {
      break
    }
    index++
  }
  bridge.textContent = bridgeScript(references)
  head.insertBefore(bridge, head.children.item(index))
}

function safeThemeValue(value: string) {
  const normalized = value.trim()
  if (!normalized || normalized.length > 512 || /url\s*\(|[<>]/iu.test(normalized) || hasControlCharacter(normalized))
    return ''
  return normalized
}

function createBridgeScript(input: {
  view: PluginManagementView
  page: PluginManagementPage
  channel: string
  session: string
  parentOrigin: string
  theme: PluginFrameTheme
  viewportHeight: number
  resourceUrls: PluginBridgeInitial['resourceUrls']
}) {
  const initial = JSON.stringify({
    target: BRIDGE_TARGET,
    version: BRIDGE_VERSION,
    channel: input.channel,
    session: input.session,
    parentOrigin: input.parentOrigin,
    plugin: { name: input.view.name },
    page: { id: input.page.id, title: input.page.title },
    theme: input.theme,
    viewportHeight: input.viewportHeight,
    resourceUrls: input.resourceUrls,
    routeTimeoutMs: PLUGIN_MANAGEMENT_TIMEOUT_MS,
    apiTimeoutMs: API_TIMEOUT_MS,
  } satisfies PluginBridgeInitial).replace(/</gu, '\\u003c')
  return `${bridgeSource};CodexProxyPluginBridge(${initial});`
}
