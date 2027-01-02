import type { PluginManagementRoute, PluginManagementView } from '@/api'
import type { actionModes, FrameAction } from '@/plugins/frame/bridge-contract'
import {
  callPluginManagementRoute,
  callPluginModelResponses,
  createPluginManagementCallbackTicket,
  pluginManagementCallbackPath,
} from '@/api'
import { API_BASE_URL } from '@/api/constants'
import { t } from '@/i18n'
import { hasControlCharacter, isRecord, MAX_BODY_BYTES, MAX_JSON_BYTES, MAX_QUERY_BYTES } from '@/plugins/frame/bridge-contract'

type ActionResult<T extends FrameAction> = typeof actionModes[T] extends 'stream'
  ? Response
  : { value?: unknown, transfer?: Transferable[] }

export type FrameActions = {
  [K in FrameAction]: (input: unknown, signal: AbortSignal) => Promise<ActionResult<K>> | ActionResult<K>
}

function routeForMessage(view: PluginManagementView, payload: Record<string, unknown>) {
  const method = typeof payload.method === 'string'
    ? payload.method.toUpperCase()
    : ''
  const path = typeof payload.path === 'string'
    ? payload.path
    : ''
  return view.routes.find(route => route.method === method && route.path === path)
}

function validateRoutePayload(route: PluginManagementRoute, payload: Record<string, unknown>) {
  const query = payload.query
  const contentType = payload.contentType
  const body = payload.body
  if (typeof query !== 'string' || query.startsWith('?') || query.includes('#') || hasControlCharacter(query))
    throw new Error(t('plugins.frame.invalidQueryParameter'))
  if (new TextEncoder().encode(query).byteLength > MAX_QUERY_BYTES)
    throw new Error(t('plugins.frame.queryParametersExceedKib'))
  if (!(body instanceof ArrayBuffer) || body.byteLength > MAX_BODY_BYTES)
    throw new Error(t('plugins.frame.invalidBody'))
  if ((route.method === 'GET' || route.method === 'HEAD') && body.byteLength > 0)
    throw new Error(t('plugins.frame.routesDoNotAcceptRequestBody', { method: route.method }))
  if (contentType !== undefined && typeof contentType !== 'string')
    throw new Error(t('plugins.frame.contentTypeIsInvalid'))
  if (typeof contentType === 'string' && !route.requestContentTypes.includes(contentType))
    throw new Error(t('plugins.frame.unregisteredContentType'))
  if (body.byteLength > 0 && typeof contentType !== 'string')
    throw new Error(t('plugins.frame.contentTypeRequired'))
  return {
    query,
    contentType: typeof contentType === 'string'
      ? contentType
      : undefined,
    body,
  }
}

function validateModelRequestPayload(payload: unknown) {
  if (!isRecord(payload))
    throw new Error(t('plugins.frame.invalidModelRequest'))
  const clientKeyId = payload.clientKeyId
  const body = payload.body
  if (
    typeof clientKeyId !== 'string'
    || !clientKeyId
    || clientKeyId !== clientKeyId.trim()
    || clientKeyId.length > 128
    || hasControlCharacter(clientKeyId)
  ) {
    throw new Error(t('plugins.frame.clientkeyidIsInvalid'))
  }
  if (typeof body !== 'string' || new TextEncoder().encode(body).byteLength > MAX_JSON_BYTES)
    throw new Error(t('plugins.frame.invalidModelBody'))
  let parsed: unknown
  try {
    parsed = JSON.parse(body)
  }
  catch {
    throw new Error(t('plugins.frame.invalidModelJson'))
  }
  if (!isRecord(parsed))
    throw new Error(t('plugins.frame.modelObjectRequired'))
  return { clientKeyId, body }
}

// 目标固定在页面当前版本。仅处理登记的能力，插件不能自行拼接宿主地址和请求头。
export function createFrameActions(view: PluginManagementView, openExternal: (value: unknown) => void): FrameActions {
  return {
    async request(input, signal) {
      if (!isRecord(input))
        throw new Error(t('plugins.frame.invalidRequestParameters'))
      const route = routeForMessage(view, input)
      if (!route)
        throw new Error(t('plugins.frame.unregisteredRequest'))
      const payload = validateRoutePayload(route, input)
      const { status, contentType, body } = await callPluginManagementRoute(view.target, {
        method: route.method,
        path: route.path,
        ...payload,
      }, { signal, silent: true })
      return {
        value: { status, contentType, body },
        transfer: [body],
      }
    },
    'callback-ticket': async function (input, signal) {
      if (!isRecord(input))
        throw new Error(t('plugins.frame.invalidCallbackTicket'))
      const { path, ttlSeconds } = input
      if (typeof path !== 'string' || !view.callbacks.some(callback => callback.path === path))
        throw new Error(t('plugins.frame.unregisteredCallback'))
      if (!Number.isSafeInteger(ttlSeconds) || Number(ttlSeconds) < 1 || Number(ttlSeconds) > 600)
        throw new Error(t('plugins.frame.invalidTicketLifetime'))
      const ticket = await createPluginManagementCallbackTicket(view.target, {
        path,
        ttlSeconds: Number(ttlSeconds),
      }, { signal, silent: true })
      const callbackPath = `${API_BASE_URL}${pluginManagementCallbackPath(view.target, path, ticket.state)}`
      return {
        value: {
          state: ticket.state,
          expiresAtMs: ticket.expiresAtMs,
          callbackUrl: new URL(callbackPath, window.location.origin).toString(),
        },
      }
    },
    'open-external': function (input) {
      openExternal(input)
      return {}
    },
    'models.responses': function (input, signal) {
      const { clientKeyId, body } = validateModelRequestPayload(input)
      return callPluginModelResponses(view.target, clientKeyId, body, signal)
    },
  }
}
