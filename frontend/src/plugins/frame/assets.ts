import type { PluginManagementResource, PluginResourceData } from '@/api'
import { generate, parse, walk } from 'css-tree'
import { t } from '@/i18n'
import { hasControlCharacter } from './bridge-contract'

const MAXIMUM_RESOURCES = 128
const MAXIMUM_RESOURCE_BYTES = 1024 * 1024
const MAXIMUM_TOTAL_BYTES = 8 * 1024 * 1024
const PATH_SEGMENT = /^(?!\.{1,2}$)[\w.-]+$/u

type Resources = Map<string, PluginManagementResource>

export interface PluginAssets {
  resources: Resources
  entries: Map<string, string>
  urls: Map<string, string>
  size: number
}

export function checkResources(resources: PluginManagementResource[]) {
  if (!resources.length || resources.length > MAXIMUM_RESOURCES)
    throw new Error(t('plugins.frame.resourceCountLimit'))
  for (const resource of resources)
    validateDeclaredPath(resource.path)
}

// 只准备静态数据。即使是预取，也不会解析入口 DOM 或执行插件脚本。
export function prepareAssets(descriptors: PluginManagementResource[], items: PluginResourceData): PluginAssets {
  if (items.length !== descriptors.length)
    throw new Error(t('plugins.frame.pageChanged'))
  const resources: Resources = new Map()
  const entries = new Map<string, string>()
  const urls = new Map<string, string>()
  const styles = new Map<string, string>()
  let total = 0
  let size = 0
  for (const [index, descriptor] of descriptors.entries()) {
    const item = items[index]
    const { path } = descriptor
    const mime = contentType(descriptor.contentType)
    if (!item || contentType(item.contentType) !== mime || resources.has(path))
      throw new Error(t('plugins.frame.resourceTypeMismatch', { path }))
    const bytes = decodeBase64(item.body)
    if (bytes.byteLength > MAXIMUM_RESOURCE_BYTES)
      throw new Error(t('plugins.frame.pluginAssetExceedsMib', { path }))
    total += bytes.byteLength
    if (total > MAXIMUM_TOTAL_BYTES)
      throw new Error(t('plugins.frame.resourceSizeLimit'))
    resources.set(path, descriptor)
    if (mime === 'text/html') {
      const html = decodeText(bytes, path)
      entries.set(path, html)
      size += html.length
    }
    else if (mime === 'text/css') {
      styles.set(path, decodeText(bytes, path))
    }
    else {
      // 二进制资源已由宿主编码，无需再次编码。
      const url = `data:${descriptor.contentType};base64,${item.body}`
      urls.set(path, url)
      size += url.length
    }
  }

  const building = new Set<string>()
  function resolve(path: string): string {
    const existing = urls.get(path)
    if (existing)
      return existing
    const css = styles.get(path)
    if (css === undefined)
      throw new Error(t('plugins.frame.htmlSubresource'))
    if (building.has(path))
      throw new Error(t('plugins.frame.cyclicCss', { path }))
    building.add(path)
    const url = dataUrl(rewriteCss(css, path, resources, resolve), resources.get(path)!.contentType)
    building.delete(path)
    urls.set(path, url)
    size += url.length
    return url
  }
  for (const path of styles.keys())
    resolve(path)
  return { resources, entries, urls, size }
}

export function rewriteCss(
  source: string,
  ownerPath: string,
  resources: Resources,
  ensureResourceUrl: (path: string) => string,
  allowImports = true,
) {
  // 按 CSS 语法区分选择器转义与资源地址，避免拒绝 Tailwind 类名或漏过转义 URL。
  const tree = parse(source, {
    context: allowImports ? 'stylesheet' : 'declarationList',
    parseRulePrelude: false,
    parseCustomProperty: true,
    onParseError(_error, fallback) {
      // 条件表达式会先尝试不同语法；只有落入原始文本兜底才算解析失败。
      if (fallback)
        throw new Error(t('plugins.frame.unsupportedPluginCssSyntax', { ownerPath }))
    },
  })
  const imported = new WeakSet<object>()
  walk(tree, function (node) {
    // 选择器不加载资源，原样保留其转义；声明值则必须完整解析后再检查地址。
    if (node.type === 'Raw' && node !== this.rule?.prelude)
      throw new Error(t('plugins.frame.invalidCss', { ownerPath }))
    if ((node.type === 'Atrule' || node.type === 'Function') && node.name.includes('\\'))
      throw new Error(t('plugins.frame.escapedCssIdentifier', { ownerPath }))
    if (node.type === 'Atrule' && node.name.toLowerCase() === 'import') {
      if (!allowImports)
        throw new Error(t('plugins.frame.inlineStyleImport'))
      const reference = node.prelude?.type === 'AtrulePrelude'
        ? node.prelude.children.first
        : null
      if (node.block || !reference || (reference.type !== 'String' && reference.type !== 'Url'))
        throw new Error(t('plugins.frame.unsupportedPluginImportSyntax', { ownerPath }))
      const path = resolveResourceReference(ownerPath, reference.value, resources)
      if (contentType(resources.get(path)?.contentType ?? '') !== 'text/css')
        throw new Error(t('plugins.frame.pluginImportTargetIsNotCss', { path }))
      reference.value = ensureResourceUrl(path)
      imported.add(reference)
    }
    if (node.type === 'Url' && !imported.has(node)) {
      if (node.value.startsWith('#'))
        return
      const path = resolveResourceReference(ownerPath, node.value, resources)
      node.value = ensureResourceUrl(path)
    }
  })
  return generate(tree)
}

export function resolveResourceReference(
  ownerPath: string,
  rawReference: string,
  resources: Resources,
) {
  const reference = rawReference.trim()
  if (
    !reference
    || reference.startsWith('/')
    || reference.startsWith('//')
    || reference.includes('\\')
    || reference.includes('%')
    || hasControlCharacter(reference)
    || /^[a-z][a-z\d+.-]*:/iu.test(reference)
  ) {
    throw new Error(t('plugins.frame.unsupportedPluginAssetUrl', { rawReference }))
  }
  const queryIndex = reference.indexOf('?')
  if (queryIndex >= 0)
    throw new Error(t('plugins.frame.resourceQuery', { rawReference }))
  if (reference.includes('#'))
    throw new Error(t('plugins.frame.resourceFragment', { rawReference }))
  const pathReference = reference
  const base = ownerPath.split('/').slice(0, -1)
  for (const segment of pathReference.split('/')) {
    if (!segment || segment === '.')
      continue
    if (segment === '..') {
      if (base.length === 0)
        throw new Error(t('plugins.frame.resourceOutsideArtifact', { rawReference }))
      base.pop()
      continue
    }
    if (!PATH_SEGMENT.test(segment))
      throw new Error(t('plugins.frame.invalidPluginAssetPathSegment', { rawReference }))
    base.push(segment)
  }
  const path = base.join('/')
  if (!resources.has(path))
    throw new Error(t('plugins.frame.unregisteredAsset', { path }))
  return path
}

export function validateDeclaredPath(path: string) {
  if (!path || path.length > 512 || path.split('/').some(segment => !PATH_SEGMENT.test(segment)))
    throw new Error(t('plugins.frame.invalidResourcePath', { path }))
}

export function contentType(value: string) {
  return value.split(';', 1)[0]?.trim().toLowerCase() ?? ''
}

function decodeBase64(encoded: string) {
  if ('fromBase64' in Uint8Array && typeof Uint8Array.fromBase64 === 'function')
    return Uint8Array.fromBase64(encoded) as Uint8Array<ArrayBuffer>
  const raw = atob(encoded)
  const bytes = new Uint8Array(raw.length)
  for (let index = 0; index < raw.length; index++)
    bytes[index] = raw.charCodeAt(index)
  return bytes
}

function decodeText(body: Uint8Array<ArrayBuffer>, path: string) {
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(body)
  }
  catch {
    throw new Error(t('plugins.frame.pluginTextAssetIsNotValidUtf', { path }))
  }
}

function dataUrl(css: string, mime: string) {
  const bytes = new TextEncoder().encode(css)
  if ('toBase64' in bytes && typeof bytes.toBase64 === 'function')
    return `data:${mime};base64,${bytes.toBase64()}`
  let binary = ''
  const chunkSize = 32 * 1024
  for (let offset = 0; offset < bytes.byteLength; offset += chunkSize)
    binary += String.fromCharCode(...bytes.subarray(offset, offset + chunkSize))
  return `data:${mime};base64,${btoa(binary)}`
}
