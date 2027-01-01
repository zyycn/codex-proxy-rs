import type { InstalledPlugin } from '../utils/catalog'
import type { PluginSourceCredential, PluginUpdateSourceBinding } from '@/api'
import { computed, shallowRef, watch } from 'vue'
import { getPluginArtifacts, getPluginDetail, getPluginSourceCredentials, getPluginUpdateSources } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notifyPluginError } from '../utils/actions'
import { currentPluginInstance } from '../utils/catalog'
import { artifactForInstance } from '../utils/model'

export function usePluginDetail() {
  const selectedPlugin = shallowRef<InstalledPlugin | null>(null)
  const credentials = shallowRef<PluginSourceCredential[]>([])
  const showDetail = shallowRef(false)
  const detailSection = shallowRef<'configurations' | 'versions'>('configurations')
  const onError = (error: unknown) => notifyPluginError(t('plugins.management.pluginDataLoadingFailed'), error)
  const detail = useRequestState(onError)
  const history = useRequestState(onError)
  const loadingPluginId = shallowRef('')
  const artifacts = computed(() => selectedPlugin.value?.artifacts ?? [])
  const instances = computed(() => selectedPlugin.value?.configurations ?? [])

  function selectVersionInstance(id: string | undefined) {
    const plugin = selectedPlugin.value
    if (!plugin || !id)
      return
    const instance = plugin.configurations.find(value => value.id === id)
    const artifact = instance && artifactForInstance(instance, plugin.artifacts)
    if (artifact)
      selectedPlugin.value = { ...plugin, versionInstanceId: id, artifact }
  }

  async function loadDetail(pluginId: string, { silent = false, resetSection = false }: { silent?: boolean, resetSection?: boolean } = {}) {
    const id = detail.start()
    loadingPluginId.value = pluginId
    history.invalidate()
    try {
      const options = { signal: detail.signal, silent: true }
      const [data, sources, credentialItems] = await Promise.all([
        getPluginDetail(pluginId, options),
        getPluginUpdateSources(options),
        getPluginSourceCredentials(options),
      ])
      if (!detail.isCurrent(id))
        return
      credentials.value = credentialItems
      if (!data) {
        showDetail.value = false
        selectedPlugin.value = null
        return
      }
      // 安装版本后详情会重载，保留管理员选中的实例，不改变服务端的列表顺序。
      const previousId = !resetSection && selectedPlugin.value?.id === pluginId
        ? selectedPlugin.value.versionInstanceId
        : undefined
      const versionInstanceId = data.configurations.find(instance => instance.id === previousId)?.id
      const current = currentPluginInstance({ configurations: data.configurations, versionInstanceId })
      const artifact = current
        ? artifactForInstance(current, data.artifacts)
        : data.artifacts[0]
      if (!artifact)
        throw new Error(t('plugins.instances.versionMissing'))
      const plugin = {
        ...data,
        id: pluginId,
        versionInstanceId,
        artifact,
        source: sources.find(value => value.pluginId === pluginId),
      }
      // 详情和初始页签一起更新，避免新建配置后按旧页签再次加载版本历史。
      if (resetSection)
        detailSection.value = current ? 'configurations' : 'versions'
      selectedPlugin.value = plugin
      return plugin
    }
    catch (error) {
      detail.fail(id, error, silent)
    }
    finally {
      detail.finish(id)
    }
  }

  async function withHistory(action?: (plugin: InstalledPlugin) => void) {
    const plugin = selectedPlugin.value
    if (!plugin || history.loading.value)
      return
    if (plugin.artifacts.length === plugin.versionCount) {
      action?.(plugin)
      return
    }
    const id = history.start()
    try {
      const items = await getPluginArtifacts({ pluginId: plugin.id }, { signal: history.signal, silent: true })
      const current = selectedPlugin.value
      if (!history.isCurrent(id) || current?.id !== plugin.id || !showDetail.value)
        return
      if (!items.some(item => item.metadata.sha256 === current.artifact.metadata.sha256))
        throw new Error(t('plugins.instances.versionMissing'))
      selectedPlugin.value = {
        ...current,
        artifacts: items.sort((a, b) => b.installedAt.localeCompare(a.installedAt)),
        versionCount: items.length,
        hasBuiltin: items.some(item => item.source.kind === 'builtin'),
      }
      action?.(selectedPlugin.value)
    }
    catch (error) {
      if (history.isCurrent(id))
        detailSection.value = 'configurations'
      history.fail(id, error)
    }
    finally {
      history.finish(id)
    }
  }

  watch([
    showDetail,
    detailSection,
    () => selectedPlugin.value?.artifacts,
  ], ([open, section, items]) => {
    if (open && section === 'versions' && items?.length !== selectedPlugin.value?.versionCount)
      void withHistory()
  })

  async function loadInstallCredentials() {
    const id = detail.start()
    loadingPluginId.value = ''
    try {
      const items = await getPluginSourceCredentials({ signal: detail.signal, silent: true })
      if (detail.isCurrent(id)) {
        credentials.value = items
        return true
      }
    }
    catch (error) {
      detail.fail(id, error)
    }
    finally {
      detail.finish(id)
    }
    return false
  }

  async function openDetail(pluginId: string) {
    if (await loadDetail(pluginId, { resetSection: true }))
      showDetail.value = true
  }

  function sourceSaved(source: PluginUpdateSourceBinding) {
    if (selectedPlugin.value?.id === source.pluginId)
      selectedPlugin.value = { ...selectedPlugin.value, source }
  }

  watch(showDetail, (visible) => {
    if (!visible) {
      history.invalidate()
      detail.invalidate()
    }
  })

  return {
    selectedPlugin,
    selectVersionInstance,
    showDetail,
    detailSection,
    credentials,
    artifacts,
    instances,
    openDetail,
    loadDetail,
    sourceSaved,
    withHistory,
    loadInstallCredentials,
    loadingPluginId: computed(() => detail.loading.value ? loadingPluginId.value : ''),
    loadingInstall: computed(() => detail.loading.value && !loadingPluginId.value),
    loadingHistory: history.loading,
  }
}
