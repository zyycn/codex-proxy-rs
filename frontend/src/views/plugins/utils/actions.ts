import type { PluginInstance } from '@/api'
import { ApiError } from '@/api/request'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'

export interface PluginRefreshContext {
  refresh: (silent?: boolean, suppressErrors?: boolean) => Promise<void>
}

export function instanceRemovalBlocked(instance: PluginInstance | null) {
  const runtime = instance?.runtime
  return Boolean(runtime?.load?.activeCalls || runtime?.status === 'draining' || runtime?.drainingRevisions.length)
}

export function checkInstanceRemoval(confirmed: PluginInstance, current: PluginInstance) {
  if (instanceRemovalBlocked(current))
    throw new Error(t('plugins.uninstall.waitForDrain', { name: current.name }))
  if (current.revision !== confirmed.revision)
    throw new Error(t('plugins.configuration.stale'))
}

// 插件操作会聚合多个静默请求，由操作边界统一反馈一次错误。
export function notifyPluginError(title: string, error: unknown): void {
  if (error instanceof ApiError && error.kind === 'cancelled')
    return
  ZNotification.error({
    message: notificationMessage(title, errorMessage(error, title)),
  })
}
