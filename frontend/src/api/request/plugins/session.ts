import type { RequestConfig, RequestContext, RequestNext } from '../contracts/request'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { ApiError, isSessionRequired } from './error'

// 会话失效是后端业务事实，登录凭据错误和 403 不清除已有会话
let unauthorizedHandled = false
let sessionGeneration = 0
let unauthorizedHandler: (() => void | Promise<void>) | undefined
let sessionRecoveryHandler: (() => Promise<boolean>) | undefined
let sessionRecovery: Promise<ApiError | undefined> | undefined
let successfulRecoveries = 0

export function setSessionRecoveryHandler(handler: () => Promise<boolean>) {
  sessionRecoveryHandler = handler
}

export function setUnauthorizedHandler(handler: () => void | Promise<void>) {
  unauthorizedHandler = handler
}

export function resetUnauthorizedHandling() {
  sessionGeneration += 1
  unauthorizedHandled = false
}

function handleUnauthorizedOnce() {
  if (unauthorizedHandled || !unauthorizedHandler)
    return
  unauthorizedHandled = true
  void Promise.resolve(unauthorizedHandler()).catch(() => {
    unauthorizedHandled = false
  })
}

function recoverSession(expired: ApiError) {
  if (sessionRecovery)
    return sessionRecovery
  const recovery = sessionRecoveryHandler!().then((authenticated) => {
    if (authenticated)
      successfulRecoveries += 1
    return authenticated ? undefined : expired
  }).finally(() => {
    if (sessionRecovery === recovery)
      sessionRecovery = undefined
  })
  sessionRecovery = recovery
  return recovery
}

function expireSession(error: ApiError, config: RequestConfig, generation: number): never {
  if (!config.signal?.aborted && generation === sessionGeneration) {
    const alreadyHandled = unauthorizedHandled
    handleUnauthorizedOnce()
    if (!config.silent && !alreadyHandled)
      ZNotification.error({ message: error.message })
  }
  throw error
}

export async function sessionPlugin(context: RequestContext, send: RequestNext) {
  const { config } = context
  const generation = sessionGeneration
  const isCurrent = context.isCurrent
  context.isCurrent = () => isCurrent() && generation === sessionGeneration
  if (!config.skipSessionRecovery && sessionRecovery) {
    const expired = await sessionRecovery
    if (expired)
      return expireSession(expired, config, generation)
  }
  if (config.signal?.aborted || generation !== sessionGeneration)
    throw ApiError.cancelled()
  const sendCurrent: RequestNext = async () => {
    const response = await send()
    if (context.isCurrent())
      return response
    // 身份已切换时丢弃迟到结果，流式传输由请求层终止
    throw ApiError.cancelled()
  }
  const recovered = successfulRecoveries
  try {
    return await sendCurrent()
  }
  catch (error) {
    if (!isSessionRequired(error) || config.signal?.aborted || generation !== sessionGeneration)
      throw error
    if (!config.skipSessionRecovery && sessionRecoveryHandler) {
      // 迟到的会话错误也须等待当前续期，Cookie 更新后原请求最多重放一次
      if ((sessionRecovery || successfulRecoveries === recovered) && await recoverSession(error))
        return expireSession(error, config, generation)
      if (!context.isCurrent())
        throw ApiError.cancelled(error.requestId)
      // 会话已恢复，保留 HTTP 拒绝状态供静默调用方判断，避免再触发失效处理。
      if (config.replayAfterSessionRecovery === false)
        throw new ApiError(t('common.errors.sessionRestored'), error.status, 'http', error.requestId)
      try {
        return await sendCurrent()
      }
      catch (retryError) {
        if (!isSessionRequired(retryError))
          throw retryError
        return expireSession(retryError, config, generation)
      }
    }
    return expireSession(error, config, generation)
  }
}
