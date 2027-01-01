import type { InstalledPlugin } from '../utils/catalog'
import { computed, shallowRef } from 'vue'
import { uninstallPlugin } from '@/api'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { instanceRemovalBlocked, notifyPluginError } from '../utils/actions'

export function usePluginUninstall(refresh: () => Promise<void>) {
  const open = shallowRef(false)
  const pending = shallowRef<InstalledPlugin | null>(null)
  const acknowledged = shallowRef(false)
  const blockedInstance = computed(() => pending.value?.configurations.find(instanceRemovalBlocked))
  const busy = shallowRef(false)
  const progress = shallowRef('')

  function request(plugin: InstalledPlugin) {
    // 固定确认范围，重试不扩大到此后新建的配置或版本。
    pending.value = {
      ...plugin,
      artifacts: [...plugin.artifacts],
      configurations: plugin.configurations.map(instance => ({ ...instance })),
    }
    acknowledged.value = false
    progress.value = ''
    open.value = true
  }

  async function confirm() {
    const plugin = pending.value
    if (!plugin || !acknowledged.value || busy.value || blockedInstance.value)
      return
    busy.value = true
    progress.value = t('plugins.uninstall.removing')
    try {
      await uninstallPlugin({
        pluginId: plugin.id,
        instances: plugin.configurations.map(({ id, revision, artifactSha256 }) => ({ id, revision, artifactSha256 })),
        artifacts: plugin.artifacts.map(item => item.metadata.sha256),
      }, { silent: true })
      open.value = false
      ZNotification.success({
        message: t('plugins.uninstall.completed'),
      })
      await refresh()
    }
    catch (cause) {
      // 失败时已有步骤可能提交，重试必须基于刷新后的剩余范围重新确认。
      open.value = false
      await refresh()
      notifyPluginError(t('plugins.uninstall.incomplete'), cause)
    }
    finally {
      busy.value = false
      progress.value = ''
    }
  }
  return {
    open,
    pending,
    acknowledged,
    blockedInstance,
    busy,
    progress,
    request,
    confirm,
  }
}
