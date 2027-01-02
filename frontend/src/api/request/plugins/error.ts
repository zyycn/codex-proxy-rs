import type { AxiosError, AxiosResponse, AxiosResponseHeaders, RawAxiosResponseHeaders } from 'axios'
import type { Problem } from '../../generated/admin'
import type { ApiProblem, FieldViolation } from '../contracts/problem'
import type { RequestContext, RequestNext } from '../contracts/request'
import { isAxiosError } from 'axios'
import { t } from '@/i18n'
import { isApiProblem } from '../contracts/problem'

export type ApiErrorKind = 'api' | 'timeout' | 'network' | 'http' | 'cancelled'

export async function errorPlugin(context: RequestContext, next: RequestNext) {
  try {
    const response = await next()
    // 插件原始响应由 rawPlugin 判定归属，插件自己的 4xx/5xx 也须原样交付
    if (!context.raw && response.status >= 400)
      throw normalizeApiResponseError(response)
    if (context.config.validateResult && !context.config.validateResult(response.data)) {
      const id = responseHeader(response.headers, 'x-request-id')
      throw new ApiError(t('errors.common.upstream-result-unknown'), response.status, 'http', id, undefined, true)
    }
    return response
  }
  catch (error) {
    throw isAxiosError(error)
      ? normalizeApiError(error)
      : error
  }
}

export class ApiError extends Error {
  constructor(
    message: string,
    public readonly status: number,
    public readonly kind: ApiErrorKind,
    public readonly requestId?: string,
    public readonly problem?: ApiProblem,
    public readonly outcomeUnknown = false,
  ) {
    super(message)
    this.name = 'ApiError'
  }

  static cancelled(requestId?: string) {
    return new ApiError(t('common.errors.canceled'), 0, 'cancelled', requestId)
  }
}

export function isTransientApiError(error: unknown): error is ApiError {
  return error instanceof ApiError && !error.outcomeUnknown
    && (error.kind === 'network' || error.kind === 'timeout' || [502, 503, 504].includes(error.status))
}

function normalizeApiError(error: AxiosError<unknown>) {
  const status = error.response?.status ?? 0
  const requestId = responseHeader(error.response?.headers, 'x-request-id')
  if (error.code === 'ERR_CANCELED')
    return ApiError.cancelled(requestId)
  if (error.code === 'ECONNABORTED' || error.code === 'ETIMEDOUT' || error.code === 'ERR_TIMEOUT')
    return new ApiError(t('common.errors.timeout'), status, 'timeout', requestId)
  if (!error.response)
    return new ApiError(t('common.errors.network'), 0, 'network', requestId)
  return normalizeApiResponseError(error.response)
}

export function normalizeApiResponseError({ data, status, headers }: AxiosResponse<unknown>) {
  const requestId = responseHeader(headers, 'x-request-id')
  const contentType = responseHeader(headers, 'content-type')?.split(';')[0]?.trim().toLowerCase()
  const body = contentType === 'application/problem+json'
    ? data
    : undefined
  const problem = isApiProblem(body) && body.status === status
    ? body
    : undefined
  // 新版服务端可能增加未知的错误类型。明确结果未知的操作仍不能自动重试
  const uncertain = !!body && typeof body === 'object' && 'outcome' in body && body.outcome === 'unknown'
  const seconds = status === 429
    ? Number(responseHeader(headers, 'retry-after'))
    : 0
  const message = uncertain && !problem
    ? t('errors.common.upstream-result-unknown')
    : Number.isSafeInteger(seconds) && seconds > 0
      ? t('common.errors.retryAfter', { seconds })
      : (problem && translate(problem)) || httpFallback(status)
  return new ApiError(message, status, problem ? 'api' : 'http', requestId, problem, uncertain)
}

// 仅使用生成契约验证过的类型与参数构造翻译键，任务与批量结果在展示时读取当前语言
function translate(problem: ApiProblem | FieldViolation) {
  const key = problem.type === '/problems/validation'
    ? 'errors.validation.summary'
    : problem.type.replace('/problems/', 'errors.').replace('/', '.')
  return t(key, 'params' in problem
    ? problem.params
    : {})
}

export function fieldMessage(error: FieldViolation) {
  return translate(error) || t('errors.validation.invalid')
}

export function problemMessage(problem: Problem) {
  if (isApiProblem(problem))
    return translate(problem) || httpFallback(problem.status)
  return t('common.errors.operation')
}

export function responseHeader(
  headers: RawAxiosResponseHeaders | AxiosResponseHeaders | undefined,
  name: string,
) {
  if (!headers)
    return undefined
  const value = typeof headers.get === 'function'
    ? headers.get(name)
    : headers[name]
  return typeof value === 'string' && value
    ? value
    : undefined
}

function httpFallback(status: number) {
  switch (status) {
    case 400:
      return t('errors.common.invalid-request')
    case 401:
      return t('errors.auth.session-required')
    case 403:
      return t('errors.auth.forbidden')
    case 404:
      return t('errors.common.not-found')
    case 408:
      return t('common.errors.timeout')
    case 409:
      return t('errors.common.conflict')
    case 413:
      return t('errors.common.payload-too-large')
    case 415:
      return t('common.errors.unsupportedFormat')
    case 422:
      return t('errors.validation.invalid')
    case 429:
      return t('errors.common.rate-limited')
    case 500:
      return t('errors.common.internal')
    case 502:
      return t('errors.common.upstream-failure')
    case 503:
      return t('errors.common.service-unavailable')
    case 504:
      return t('common.errors.upstreamTimeout')
    default:
      return status > 0
        ? t('common.errors.http', { status })
        : t('common.errors.request')
  }
}

export function isSessionRequired(error: unknown): error is ApiError & { status: 401 } {
  return error instanceof ApiError && error.status === 401 && error.problem?.type === '/problems/auth/session-required'
}
