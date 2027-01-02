import type * as Contract from '../../generated/admin'
import type { RequestConfig, RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request, { requestRaw, requestStream } from '../../request'

// 管理路由可能执行长任务，HTTP 与页面桥使用同一等待上限。
export const PLUGIN_MANAGEMENT_TIMEOUT_MS = 180_000

const MAXIMUM_MANAGEMENT_BODY_BYTES = 1024 * 1024
const PLUGIN_RESPONSE_HEADER = 'x-cpr-plugin-response'

export type PluginManagementCallbackTicket = Contract.PluginManagementCallbackTicket
export type PluginManagementTarget = Contract.PluginManagementTarget
export type PluginManagementPage = Contract.PluginManagementPage
export type PluginManagementRoute = Contract.PluginManagementRoute
export type PluginManagementResource = Contract.PluginManagementResource
export type PluginManagementCallback = Contract.PluginManagementCallback
export type PluginManagementView = Contract.PluginManagementView

export interface PluginManagementRawRequest {
  method: string
  path: string
  query?: string
  contentType?: string
  body?: ArrayBuffer
}

export function getPluginManagementViews(options: RequestOptions = {}) {
  return request<Contract.GetPluginManagementViewsResponse>({
    ...adminRoutes.get_plugin_management_views,
    ...options,
  })
}

export type PluginResourceData = Contract.GetPluginManagementResourcesStatus200

export function getPluginResources(
  target: PluginManagementTarget,
  paths: Contract.GetPluginManagementResourcesBody,
  options: RequestOptions & { validateOnly?: boolean },
) {
  const { validateOnly, ...config } = options
  return request<PluginResourceData | undefined>({
    ...adminRoutes.get_plugin_management_resources(targetParams(target)),
    params: validateOnly
      ? { validateOnly } satisfies Contract.GetPluginManagementResourcesQuery
      : undefined,
    data: paths,
    ...config,
  })
}

export function callPluginManagementRoute(
  target: PluginManagementTarget,
  call: PluginManagementRawRequest,
  options: RequestOptions = {},
) {
  // 所有桥接方法共享路径模板，实际方法来自宿主校验过的插件路由声明。
  const { url } = adminRoutes.get_plugin_management_route({
    ...targetParams(target),
    path: call.path,
  })
  const query = call.query
    ? `?${call.query}`
    : ''
  return requestPluginManagementRaw({
    url: `${url}${query}`,
    method: call.method,
    data: call.body?.byteLength ? call.body : undefined,
    headers: call.contentType
      ? { 'Content-Type': call.contentType }
      : undefined,
    timeout: PLUGIN_MANAGEMENT_TIMEOUT_MS,
    ...options,
  })
}

export function callPluginModelResponses(
  target: PluginManagementTarget,
  clientKeyId: string,
  body: string,
  signal: AbortSignal,
) {
  const route = adminRoutes.call_plugin_model_responses(targetParams(target))
  const query = new URLSearchParams({ clientKeyId } satisfies Contract.CallPluginModelResponsesQuery)
  return requestStream({
    ...route,
    url: `${route.url}?${query}`,
    data: body,
    timeout: 0,
    silent: true,
    headers: {
      'accept': 'application/json, text/event-stream',
      'Content-Type': 'application/json',
    },
    fetchOptions: { cache: 'no-store', redirect: 'error', referrerPolicy: 'no-referrer' },
    signal,
  }, {
    maximumBytes: MAXIMUM_MANAGEMENT_BODY_BYTES,
    accept: ({ header }) => header(PLUGIN_RESPONSE_HEADER) === '1',
  })
}

export function createPluginManagementCallbackTicket(
  target: PluginManagementTarget,
  data: Contract.CreatePluginManagementCallbackTicketBody,
  options: RequestOptions = {},
) {
  return request<Contract.CreatePluginManagementCallbackTicketResponse>({
    ...adminRoutes.create_plugin_management_callback_ticket(targetParams(target)),
    data,
    ...options,
  })
}

export function pluginManagementCallbackPath(
  target: PluginManagementTarget,
  path: string,
  state: string,
) {
  const { url } = adminRoutes.get_plugin_management_callback({
    ...targetParams(target),
    path,
  })
  return `${url}?state=${encodeURIComponent(state)}`
}

function targetParams(target: PluginManagementTarget) {
  return {
    instance_id: target.instanceId,
    artifact_sha256: target.artifactSha256,
    revision: target.revision,
  }
}

function requestPluginManagementRaw(config: RequestConfig) {
  return requestRaw(config, {
    maximumBytes: MAXIMUM_MANAGEMENT_BODY_BYTES,
    accept: ({ header }) => header(PLUGIN_RESPONSE_HEADER) === '1',
  })
}
