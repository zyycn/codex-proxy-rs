import type { RequestOptions } from '../request'
import type { RequestLocation, RequestLocationDetection } from '../types/location'
import type { AccountUpstream } from './accounts'
import type { AccountGroupRef } from './groups'
import request, { requestOnce } from '../request'

export interface DetectedProxyLocation {
  location: RequestLocation
  exitIpv4: string | null
  exitIpv6: string | null
  detectedAt: string
}

export interface OutboundProxyTest {
  location: RequestLocationDetection
  success: boolean
  latencyMs: number
  exitIp: string | null
  exitIpv4: string | null
  exitIpv6: string | null
  message: string
}

export const proxyDisabledPolicies = ['deployment_default', 'pause_requests'] as const
export type ProxyDisabledPolicy = typeof proxyDisabledPolicies[number]

export interface OutboundProxyRecord {
  maxWebsocketConnections: number
  enabled: boolean
  disabledPolicy: ProxyDisabledPolicy
  autoLocation: boolean
  detectedLocation: DetectedProxyLocation | null
  location: RequestLocation | null
  id: string
  name: string
  endpoint: string
  hasAuthentication: boolean
  revision: number
  accountCount: number
  lastTestAt: string | null
  lastTestAtDisplay: string | null
  lastTest: OutboundProxyTest | null
  createdAt: string
  createdAtDisplay: string
  updatedAt: string
  updatedAtDisplay: string
}

interface ProxyPage {
  items: OutboundProxyRecord[]
  page: { page: number, pageSize: number, total: number, totalPages: number }
}

export interface OutboundProxyAccount {
  platformIcon?: string | null
  upstream: AccountUpstream | null
  id: string
  name: string
  email: string | null
  provider: string
  authenticationKind: string
  planType: string | null
  planTypeDisplay: string | null
  groups: AccountGroupRef[]
  enabled: boolean
}

interface ProxyAccountPage {
  items: OutboundProxyAccount[]
  page: ProxyPage['page']
}

interface ProxyListParams {
  page: number
  pageSize: number
  search?: string
}

interface ProxyAccountListParams extends ProxyListParams {
  proxyId: string
}

interface ProxyAccountRemoveParam {
  proxyId: string
  accountIds: string[]
}

interface ProxyCreateParam {
  name: string
  proxyUrl: string
  maxWebsocketConnections?: number
  autoLocation?: boolean
  location?: RequestLocation | null
}

interface ProxyIdParam {
  id: string
  revision: number
}

interface ProxyUpdateParam extends ProxyIdParam {
  name: string
  enabled?: boolean
  disabledPolicy?: ProxyDisabledPolicy
  maxWebsocketConnections?: number
  proxyUrl?: string
  autoLocation?: boolean
  location?: RequestLocation | null
}

interface ProxyTestParam extends ProxyIdParam {
  detectLocation?: boolean
}

interface ProxyProbeParam {
  useDeploymentProxy?: boolean
  proxyUrl: string
  detectLocation?: boolean
}

interface ProxyMutationResponse {
  configRevision: number
}

export function getProxyAccounts(data: ProxyAccountListParams, options: RequestOptions = {}) {
  return request<ProxyAccountPage>({
    url: '/api/admin/proxies/accounts',
    method: 'GET',
    params: data,
    ...options,
  })
}

export function removeProxyAccounts(data: ProxyAccountRemoveParam, options: RequestOptions = {}) {
  return requestOnce<ProxyMutationResponse>({
    url: '/api/admin/proxies/accounts/remove',
    method: 'POST',
    data,
    ...options,
  })
}

export const MAX_PROXY_BATCH_SIZE = 100

export type ProxyBatchResult<T>
  = | { status: 'succeeded', data: T }
    | { status: 'failed', httpStatus: number, code: number, message: string }
    | { status: 'skipped' }

interface ProxyMutation extends ProxyMutationResponse {
  record: OutboundProxyRecord
}

export function getProxies(data: ProxyListParams, options: RequestOptions = {}) {
  return request<ProxyPage>({
    url: '/api/admin/proxies',
    method: 'GET',
    params: data,
    ...options,
  })
}

export function createProxy(data: ProxyCreateParam[], options: RequestOptions = {}) {
  return request<ProxyBatchResult<ProxyMutation>[]>({
    url: '/api/admin/proxies/create',
    method: 'POST',
    data,
    timeout: 25000 * Math.max(1, data.length),
    ...options,
  })
}

export function updateProxy(data: ProxyUpdateParam) {
  return request<ProxyMutation>({
    url: '/api/admin/proxies/update',
    method: 'POST',
    data,
    timeout: 25000,
  })
}

export function deleteProxies(data: ProxyIdParam[], options: RequestOptions = {}) {
  return request<ProxyBatchResult<ProxyMutationResponse>[]>({
    url: '/api/admin/proxies/delete',
    method: 'POST',
    data,
    ...options,
  })
}

export function testProxy(data: ProxyTestParam[], options: RequestOptions = {}) {
  return request<ProxyBatchResult<OutboundProxyRecord>[]>({
    url: '/api/admin/proxies/test',
    method: 'POST',
    data,
    timeout: 25000 * Math.max(1, Math.ceil(data.length / 2)),
    ...options,
  })
}

export function probeProxy(data: ProxyProbeParam, options: RequestOptions = {}) {
  return request<OutboundProxyTest>({
    url: '/api/admin/proxies/probe',
    method: 'POST',
    data,
    timeout: 25000,
    ...options,
  })
}

export interface ProxyTestTarget {
  name: string
  url: string
}

export interface ProxyTestTargets {
  revision: number
  targets: ProxyTestTarget[]
}

export type TargetProbeResult = { latencyMs: number } & (
  | { kind: 'http', status: number, exitIp: string | null }
  | { kind: 'failed', message: string }
)

export function getProxyTestTargets(options: RequestOptions = {}) {
  return request<ProxyTestTargets>({
    url: '/api/admin/proxies/targets',
    method: 'GET',
    ...options,
  })
}

export function saveProxyTestTargets(data: ProxyTestTargets, options: RequestOptions = {}) {
  return request<ProxyTestTargets>({
    url: '/api/admin/proxies/targets',
    method: 'POST',
    data,
    retry: false,
    ...options,
  })
}

export function testProxyTarget(data: { proxyId: string, targetName: string, revision: number }, options: RequestOptions = {}) {
  return request<{ proxyName: string, result: TargetProbeResult }>({
    url: '/api/admin/proxies/targets/test',
    method: 'POST',
    data,
    timeout: 20000,
    retry: false,
    ...options,
  })
}
