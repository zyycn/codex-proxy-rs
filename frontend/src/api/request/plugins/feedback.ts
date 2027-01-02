import type { RequestContext, RequestNext } from '../contracts/request'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { ApiError, isSessionRequired } from './error'

// 共享刷新 Promise 的同一个失败只提示一次，弱引用不保留已结束请求
const reported = new WeakSet<ApiError>()

function feedbackMessage(error: ApiError) {
  const problem = error.problem
  if (problem && 'params' in problem) {
    if ('version' in problem.params)
      return notificationMessage(t('common.errors.checkMigration'), error.message)
    if ('field' in problem.params)
      return notificationMessage(t('common.errors.checkPlugin'), error.message)
  }
  return error.message
}

export async function feedbackPlugin(context: RequestContext, next: RequestNext) {
  try {
    return await next()
  }
  catch (error) {
    if (error instanceof ApiError && error.kind !== 'cancelled' && !isSessionRequired(error)
      && !context.config.silent && context.isCurrent() && !reported.has(error)) {
      reported.add(error)
      const handled = error.problem?.type === '/problems/validation'
        && context.config.onValidationError?.(error.problem.errors)
      if (!handled) {
        ZNotification.error({
          message: feedbackMessage(error),
        })
      }
    }
    throw error
  }
}
