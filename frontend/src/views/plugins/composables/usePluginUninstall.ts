import type { InstalledPlugin } from '../utils/catalog'
import { computed, shallowRef } from 'vue'
import { deletePluginArtifact, deletePluginInstance, disablePluginInstance, getPluginArtifacts, getPluginDetail } from '@/api'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { checkProviderRemoval, notifyPluginError, providerRemovalBlocked } from '../utils/actions'

export function usePluginUninstall(refresh: () => Promise<void>) {
  const open = shallowRef(false)
  const pending = shallowRef<InstalledPlugin | null>(null)
  const acknowledged = shallowRef(false)
  const blockedInstance = computed(() => pending.value?.configurations.find(providerRemovalBlocked))
  const busy = shallowRef(false)
  const progress = shallowRef('')

  function request(plugin: InstalledPlugin) {
    // 固定确认范围，重试不扩大到此后新建的配置或版本。
    pending.value = {
      ...plugin,
      artifacts: [...plugin.artifacts],
      configurations: [...plugin.configurations],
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
    const options = { silent: true }
    try {
      const current = (await getPluginDetail(plugin.id, options))?.configurations ?? []
      const ids = new Set(plugin.configurations.map(instance => instance.id))
      if (current.some(instance => !ids.has(instance.id)))
        throw new Error(t('plugins.uninstall.newConfiguration'))
      // 所有实例都复核后再开始停用，避免先删除其他实例才发现仍有在途请求。
      for (const configured of plugin.configurations) {
        const instance = current.find(value => value.id === configured.id)
        if (!instance)
          continue
        if (instance.artifactSha256 !== configured.artifactSha256)
          throw new Error(t('plugins.uninstall.versionChanged', { name: instance.name }))
        checkProviderRemoval(configured, instance)
      }
      for (const instance of current) {
        progress.value = t('plugins.uninstall.removingConfiguration', { name: instance.name })
        if (instance.enabled)
          await disablePluginInstance({ id: instance.id }, options)
        await deletePluginInstance({ id: instance.id }, options)
      }
      const remaining = await getPluginArtifacts(plugin.id, options)
      for (const artifact of plugin.artifacts) {
        if (!remaining.some(value => value.metadata.sha256 === artifact.metadata.sha256))
          continue
        progress.value = t('plugins.deletingVersion', { version: artifact.metadata.version })
        await deletePluginArtifact({ sha256: artifact.metadata.sha256 }, options)
      }
      if (await getPluginDetail(plugin.id, options))
        throw new Error(t('plugins.uninstall.newVersion'))
      open.value = false
      ZNotification.success({
        message: t('plugins.uninstall.completed'),
      })
      await refresh()
    }
    catch (cause) {
      // 卸载不是跨请求事务，刷新已完成的步骤后提示失败原因，可从剩余部分重试。
      await refresh()
      notifyPluginError(t('plugins.uninstall.incomplete'), cause)
    }
    finally {
      busy.value = false
      if (open.value)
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
