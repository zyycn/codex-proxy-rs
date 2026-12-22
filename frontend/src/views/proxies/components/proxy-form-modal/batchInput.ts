import { MAX_PROXY_BATCH_SIZE } from '@/api'
import { t } from '@/i18n'

export const MAX_BATCH_INPUT_BYTES = 512 * 1024

export interface ProxyBatchInput {
  line: number
  raw: string
  name: string
  proxyUrl: string
  endpoint: string
  error: string
}

// 简写只转换录入格式，完整 URL 原样交给后端的 OutboundProxy 校验
function proxyUrlFromLine(value: string, protocol: string): string {
  if (/^[a-z][a-z\d+.-]*:\/\//iu.test(value))
    return value
  const fields = /^(\[[^\]]+\]|[^:\s]+):(\d+)(?::([^:]*):(.*))?$/u.exec(value)
  if (!fields)
    throw new Error(t('proxies.batchTest.invalidProxyFormat'))
  const [, host, port, username, password] = fields
  const url = new URL(`${protocol}://${host}:${port}`)
  if (url.username || url.password || (url.pathname && url.pathname !== '/') || url.search || url.hash)
    throw new Error(t('proxies.batchTest.invalidAddress'))
  url.username = encodeURIComponent(username ?? '')
  url.password = encodeURIComponent(password ?? '')
  return url.toString()
}

function safeEndpoint(proxyUrl: string): string {
  try {
    const url = new URL(proxyUrl)
    url.username = ''
    url.password = ''
    url.pathname = ''
    url.search = ''
    url.hash = ''
    return url.toString()
  }
  catch {
    return ''
  }
}

export function parseProxyBatch(text: string, prefix: string, protocol: string): ProxyBatchInput[] {
  const seen = new Map<string, number>()
  let ordinal = 0
  return text.split(/\r\n|\n|\r/u).flatMap((raw, index) => {
    const value = raw.trim()
    if (!value)
      return []
    const line = index + 1
    const name = `${prefix.trim() || t('proxies.batchCreate.proxy')}-${String(++ordinal).padStart(3, '0')}`
    let proxyUrl = ''
    let error = ''
    try {
      proxyUrl = proxyUrlFromLine(value, protocol)
      const earlier = seen.get(proxyUrl)
      if (earlier !== undefined)
        error = t('proxies.batchTest.duplicateOfLine', { earlier })
      else
        seen.set(proxyUrl, line)
    }
    catch {
      // 解析器的异常可能携带认证信息，界面只显示固定格式说明
      error = t('proxies.batchTest.formatHelp')
    }
    return [
      {
        line,
        raw: value,
        name,
        proxyUrl,
        endpoint: safeEndpoint(proxyUrl),
        error,
      },
    ]
  })
}

export function proxyBatchInputError(text: string, count: number): string {
  if (new TextEncoder().encode(text).length > MAX_BATCH_INPUT_BYTES)
    return t('proxies.batchTest.proxyListCannotExceedKib')
  if (count > MAX_PROXY_BATCH_SIZE)
    return t('proxies.batchTest.addUpToProxiesAtTime', { value: MAX_PROXY_BATCH_SIZE })
  return ''
}
