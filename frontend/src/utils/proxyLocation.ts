import type { AccountProxySummary, OutboundProxyRecord } from '@/api'
import { t } from '@/i18n'
import { numberLocale } from './format'

const flags = import.meta.glob<string>('/node_modules/circle-flags/flags/??.svg', { eager: true, import: 'default', query: '?url&no-inline' })

type ProxyLocationSource = AccountProxySummary | Partial<Pick<OutboundProxyRecord, 'detectedLocation' | 'lastTest'>>

function exitTest(proxy: ProxyLocationSource) {
  if ('lastTestSuccess' in proxy)
    return proxy
  const test = proxy.lastTest
  return test && {
    lastTestSuccess: test.success,
    locationStatus: test.location.status,
    exitIpv4: test.exitIpv4,
    exitIpv6: test.exitIpv6,
  }
}

export function proxyExitLocation(proxy: ProxyLocationSource) {
  const detected = proxy.detectedLocation
  const test = exitTest(proxy)
  if (!detected || !test?.lastTestSuccess || test.locationStatus === 'failed' || test.locationStatus === 'conflict')
    return null
  // 未请求解析的测试也可能换出口，旧地区不能套到新的 IP 上
  if (test.exitIpv4 !== detected.exitIpv4 || test.exitIpv6 !== detected.exitIpv6)
    return null
  return detected.location
}

export function proxyExitUnavailableLabel(proxy: ProxyLocationSource) {
  const test = exitTest(proxy)
  if (test?.lastTestSuccess === false)
    return t('proxies.region.connectionFailed')
  if (test?.locationStatus === 'conflict')
    return t('proxies.region.regionalConflict')
  if (test?.locationStatus === 'failed')
    return t('proxies.region.parsingFailed')
  return t('proxies.region.exitNotRecognized')
}

export function countryName(code: string): string {
  return /^[A-Z]{2}$/u.test(code)
    ? new Intl.DisplayNames([
      numberLocale(),
    ], { type: 'region', fallback: 'code' }).of(code) ?? code
    : code
}

export function countryFlagUrl(code: string): string | undefined {
  return /^[A-Z]{2}$/u.test(code)
    ? flags[`/node_modules/circle-flags/flags/${code.toLowerCase()}.svg`]
    : undefined
}
