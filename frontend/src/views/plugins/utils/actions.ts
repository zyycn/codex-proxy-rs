import type { PluginInstance } from '@/api'
import { isEqual } from 'es-toolkit'
import { ApiError } from '@/api/request'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'

export interface PluginRefreshContext {
  refresh: (silent?: boolean, suppressErrors?: boolean) => Promise<void>
}

export function providerRemovalBlocked(instance: PluginInstance | null) {
  return Boolean(instance?.providerImpact && (instance.providerImpact.activeRequestCount || instance.runtime.load?.activeCalls
    || instance.runtime.status === 'draining' || instance.runtime.drainingRevisions.length))
}

export function checkProviderRemoval(confirmed: PluginInstance, current: PluginInstance) {
  if (providerRemovalBlocked(current))
    throw new Error(t('plugins.uninstall.waitForDrain', { name: current.name }))
  if (!isEqual(current.providerImpact, confirmed.providerImpact))
    throw new Error(t('plugins.uninstall.impactChanged', { name: current.name }))
}

// 插件操作会聚合多个静默请求，由操作边界统一反馈一次错误。
export function notifyPluginError(title: string, error: unknown): void {
  if (error instanceof ApiError && error.kind === 'cancelled')
    return
  ZNotification.error({
    message: errorMessage(error, title),
  })
}
