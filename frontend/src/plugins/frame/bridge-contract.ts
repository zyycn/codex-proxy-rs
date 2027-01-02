export const BRIDGE_TARGET = 'codex-proxy-plugin-management'
export const BRIDGE_VERSION = 2
export const MAX_BODY_BYTES = 1024 * 1024
export const MAX_QUERY_BYTES = 8192
export const MAX_JSON_BYTES = 8 * 1024 * 1024
export const MAX_CHUNK_BYTES = 64 * 1024
export const STREAM_TIMEOUT_MS = 10 * 60 * 1000
export const STREAM_IDLE_MS = 30 * 1000

// 只有宿主登记的操作可调用。容量按返回方式共享，调用方不能指定超时、配额或目标。
export const actionModes = {
  'request': 'value',
  'callback-ticket': 'value',
  'open-external': 'value',
  'models.responses': 'stream',
} as const
export type FrameAction = keyof typeof actionModes
export type CallMode = typeof actionModes[FrameAction]
export const callLimits = { value: 8, stream: 4 } as const

export type PluginPageMessageType = 'call' | 'pull' | 'cancel' | 'resize'
export type FrameReplyType = 'result' | 'response' | 'chunk' | 'complete' | 'error'

export interface PluginBridgeMessage {
  target: string
  version: number
  channel: string
  session: string
  type: string
  id: number
  payload?: unknown
}

export interface RouteRequest {
  method: string
  path: string
  query?: string
  contentType?: string
  body?: string | ArrayBuffer | ArrayBufferView
  signal?: AbortSignal
}

export interface RouteReply {
  status: number
  contentType: string
  body: ArrayBuffer
}

export interface PluginCallbackTicket {
  state: string
  expiresAtMs: number
  callbackUrl: string
}

export interface PluginModelRequest {
  clientKeyId: string
  body: Record<string, unknown>
  signal?: AbortSignal
}

// 注入 API 的公开类型与实际安装对象共用合同，不暴露内部消息或资源索引
export interface PluginHostBridge {
  readonly version: typeof BRIDGE_VERSION
  readonly plugin: Readonly<{ name: string }>
  readonly page: Readonly<{ id: string, title: string }>
  readonly theme: 'light' | 'dark'
  request: (input: RouteRequest) => Promise<RouteReply>
  callbackTicket: (input: { path: string, ttlSeconds: number }) => Promise<PluginCallbackTicket>
  openExternal: (url: string) => Promise<void>
  resourceUrl: (path: string) => string
  readonly models: Readonly<{ responses: (input: PluginModelRequest) => Promise<Response> }>
}

export interface PluginFrameTheme {
  name: 'light' | 'dark'
  tokens: Record<string, string>
}

export interface PluginBridgeInitial {
  target: string
  version: typeof BRIDGE_VERSION
  channel: string
  session: string
  parentOrigin: string
  plugin: { name: string }
  page: { id: string, title: string }
  theme: PluginFrameTheme
  viewportHeight: number
  // 数字引用位于桥脚本之前、已解析的 head 子元素，字符串用于其余资源。
  resourceUrls: Record<string, string | number>
  routeTimeoutMs: number
  apiTimeoutMs: number
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

export function isPluginBridgeRequest(value: unknown): value is PluginBridgeMessage {
  return isRecord(value)
    && value.target === BRIDGE_TARGET
    && value.version === BRIDGE_VERSION
    && typeof value.channel === 'string'
    && typeof value.session === 'string'
    && typeof value.type === 'string'
    && Number.isSafeInteger(value.id)
    && Number(value.id) > 0
}

export function hasControlCharacter(value: string) {
  return [...value].some((character) => {
    const code = character.codePointAt(0) ?? 0
    return code < 0x20 || code === 0x7F
  })
}
