import type { InstalledPlugin } from '../utils/catalog'
import { computed, shallowRef } from 'vue'
import { deletePluginArtifact, deletePluginInstance, disablePluginInstance, getPluginArtifacts, getPluginDetail } from '@/api'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { checkInstanceRemoval, instanceRemovalBlocked, notifyPluginError } from '../utils/actions'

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
    const options = { silent: true }
    try {
      const current = (await getPluginDetail(plugin.id, options))?.configurations ?? []
      const confirmed = new Map(plugin.configurations.map(instance => [instance.id, instance]))
      // 所有实例都复核后再开始停用，避免先删除其他实例才发现仍有在途请求。
      const removals = current.map((instance) => {
        const snapshot = confirmed.get(instance.id)
        if (!snapshot)
          throw new Error(t('plugins.uninstall.newConfiguration'))
        if (instance.artifactSha256 !== snapshot.artifactSha256)
          throw new Error(t('plugins.uninstall.versionChanged', { name: instance.name }))
        checkInstanceRemoval(snapshot, instance)
        return { instance, snapshot }
      })
      for (const { instance, snapshot } of removals) {
        progress.value = t('plugins.uninstall.removingConfiguration', { name: instance.name })
        if (instance.enabled) {
          // 停用会更新实例版本。删除失败后重试时，只接受本次停用写入的版本。
          const result = await disablePluginInstance({ id: instance.id }, options)
          snapshot.revision = result.configRevision
        }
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
