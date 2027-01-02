import type { BatchResult } from '../types/batch'
import type { RawResponse, RawResponseOptions, RequestConfig, RequestContext, RequestNext, RequestPlugin } from './types'
import axios from 'axios'
import { API_BASE_URL, API_TIMEOUT_MS } from '../constants'
import { errorPlugin } from './plugins/error'
import { feedbackPlugin } from './plugins/feedback'
import { rawPlugin } from './plugins/raw'
import { retryPlugin } from './plugins/retry'
import { sessionPlugin } from './plugins/session'

export { ApiError, fieldMessage, problemMessage } from './plugins/error'
export { resetUnauthorizedHandling, setSessionRecoveryHandler, setUnauthorizedHandler } from './plugins/session'
export type { RawResponse, RawResponseMeta, RawResponseOptions, RequestConfig, RequestOptions } from './types'

const http = axios.create({
  baseURL: API_BASE_URL,
  timeout: API_TIMEOUT_MS,
  withCredentials: true,
})

// 从外到内：提示、会话恢复、重试、错误归一化、原始响应处理、实际传输
const plugins: RequestPlugin[] = [
  feedbackPlugin,
  sessionPlugin,
  retryPlugin,
  errorPlugin,
  rawPlugin,
]

function execute(config: RequestConfig, raw?: RawResponseOptions, stream = false) {
  const context: RequestContext = {
    config,
    raw,
    stream,
    isCurrent: () => !config.signal?.aborted,
  }
  const transport: RequestNext = () => http.request<unknown>(context.config)
  return plugins.reduceRight<RequestNext>((next, plugin) => () => plugin(context, next), transport)()
}

export default async function request<T = unknown>(config: RequestConfig): Promise<T> {
  const { data, status } = await execute(config)
  return (status === 204
    ? undefined
    : data) as T
}

// 整批操作可能已部分提交，只允许用户核对结果后显式重试。
export function requestOnce<T>(config: RequestConfig): Promise<T> {
  return request<T>({ ...config, retry: false, skipSessionRecovery: true })
}

export async function requestBatch<T>(config: RequestConfig) {
  const { items } = await requestOnce<{ items: BatchResult<T>[] }>(config)
  return items
}

export async function requestRaw(config: RequestConfig, options: RawResponseOptions): Promise<RawResponse> {
  const { data } = await execute({ retry: false, ...config }, options)
  return data as RawResponse
}

export async function requestStream(config: RequestConfig, options: RawResponseOptions): Promise<Response> {
  // 成功正文保持流式交付；宿主错误仍由同一管线识别和恢复，禁止网络错误重放写操作
  const controller = new AbortController()
  const signal = config.signal
    ? AbortSignal.any([config.signal, controller.signal])
    : controller.signal
  try {
    const { data } = await execute({
      ...config,
      adapter: 'fetch',
      retry: false,
      signal,
    }, options, true)
    return data as Response
  }
  catch (error) {
    controller.abort()
    throw error
  }
}
