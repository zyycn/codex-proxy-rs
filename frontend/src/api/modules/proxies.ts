import type * as Contract from '../generated/admin'
import type { BatchResult, RequestOptions } from '../request'
import { adminRoutes } from '../generated/admin'
import request, { requestBatch } from '../request'

export const MAX_PROXY_BATCH_SIZE = 100

export type DetectedProxyLocation = Contract.DetectedProxyLocation
export type OutboundProxyTest = Contract.ProxyTestView
export type ProxyDisabledPolicy = Contract.ProxyDisabledPolicy
export type OutboundProxyRecord = Contract.ProxyView
export type OutboundProxyAccount = Contract.ProxyAccountView
export type ProxyBatchResult<T> = BatchResult<T>
export type ProxyTestTarget = Contract.ProxyTestTarget
export type ProxyTestTargets = Contract.ProxyTestTargets
export type TargetProbeResult = Contract.TargetProbeResult

type CreatedProxy = Omit<Contract.CreatedProxyView, 'test'> & { test?: ProxyBatchResult<OutboundProxyRecord> }

export function getProxyAccounts(params: Contract.ListProxyAccountsQuery, options: RequestOptions = {}) {
  return request<Contract.ListProxyAccountsResponse>({
    ...adminRoutes.list_proxy_accounts,
    params,
    ...options,
  })
}

export function removeProxyAccount(data: Contract.RemoveProxyAccountBody) {
  return request<Contract.RemoveProxyAccountResponse>({
    ...adminRoutes.remove_proxy_account,
    data,
  })
}

export function getProxies(params: Contract.ListProxiesQuery, options: RequestOptions = {}) {
  return request<Contract.ListProxiesResponse>({
    ...adminRoutes.list_proxies,
    params,
    ...options,
  })
}

export function createProxy(data: Contract.CreateProxiesBody, options: RequestOptions & { params?: Contract.CreateProxiesQuery } = {}) {
  return requestBatch<CreatedProxy>({
    ...adminRoutes.create_proxies,
    data,
    timeout: 25000 * Math.max(1, data.length),
    ...options,
  }, data.length)
}

export function updateProxy(data: Contract.UpdateProxyBody) {
  return request<Contract.UpdateProxyResponse>({
    ...adminRoutes.update_proxy,
    data,
    timeout: 25000,
  })
}

export function deleteProxies(data: Contract.DeleteProxiesBody, options: RequestOptions = {}) {
  return requestBatch<Contract.ConfigRevisionData>({
    ...adminRoutes.delete_proxies,
    data,
    ...options,
  }, data.length)
}

export function testProxy(data: Contract.TestProxiesBody, options: RequestOptions = {}) {
  return requestBatch<OutboundProxyRecord>({
    ...adminRoutes.test_proxies,
    data,
    timeout: 25000 * Math.max(1, Math.ceil(data.length / 2)),
    ...options,
  }, data.length)
}

export function probeProxy(data: Contract.ProbeProxyBody, options: RequestOptions = {}) {
  return request<Contract.ProbeProxyResponse>({
    ...adminRoutes.probe_proxy,
    data,
    timeout: 25000,
    ...options,
  })
}

export function getProxyTestTargets(options: RequestOptions = {}) {
  return request<Contract.GetProxyTestTargetsResponse>({
    ...adminRoutes.get_proxy_test_targets,
    ...options,
  })
}

export function saveProxyTestTargets(data: Contract.SaveProxyTestTargetsBody, options: RequestOptions = {}) {
  return request<Contract.SaveProxyTestTargetsResponse>({
    ...adminRoutes.save_proxy_test_targets,
    data,
    retry: false,
    ...options,
  })
}

export function testProxyTargets(data: Contract.TestProxyTargetsBody, options: RequestOptions = {}) {
  return requestBatch<Contract.ProxyTargetTestView>({
    ...adminRoutes.test_proxy_targets,
    data,
    timeout: 20000 * Math.max(1, Math.ceil(data.proxyIds.length / 2)),
    ...options,
  }, data.proxyIds.length)
}
