import type { PluginUpdateSelection } from './usePluginUpdateCheck'
import type { PluginArtifactMutationResponse, PluginInstance } from '@/api'
import { storeToRefs } from 'pinia'
import { onMounted } from 'vue'
import { t } from '@/i18n'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'
import { notifyPluginError } from '../utils/actions'
import { currentPluginInstance } from '../utils/catalog'
import { usePluginArtifactActions } from './usePluginArtifactActions'
import { usePluginCatalog } from './usePluginCatalog'
import { usePluginCredentials } from './usePluginCredentials'
import { usePluginDetail } from './usePluginDetail'
import { usePluginInstallation } from './usePluginInstallation'
import { usePluginInstances } from './usePluginInstances'
import { usePluginUninstall } from './usePluginUninstall'
import { usePluginUpdateCheck } from './usePluginUpdateCheck'
import { usePluginVersions } from './usePluginVersions'

export function usePluginManagement() {
  const detail = usePluginDetail()
  const { selectedPlugin, showDetail, detailSection, artifacts, instances, credentials } = detail
  const extensionDirectory = usePluginViewsStore()
  const { views: extensions } = storeToRefs(extensionDirectory)
  const catalog = usePluginCatalog(selectedPlugin, showDetail, () => refreshRelated(true), () => refreshExtensions(true))

  async function refreshExtensions(silent = false) {
    try {
      await extensionDirectory.refresh(true)
    }
    catch (error) {
      if (!silent)
        notifyPluginError(t('plugins.management.pageLoadFailed'), error)
    }
  }

  const artifactActions = usePluginArtifactActions({ refresh })
  const credentialActions = usePluginCredentials({ credentials })
  function showConfigurations() {
    detailSection.value = 'configurations'
    showDetail.value = Boolean(selectedPlugin.value)
  }
  const instanceActions = usePluginInstances({
    refresh,
    artifacts,
    onSaved: showConfigurations,
  })
  const versionActions = usePluginVersions({
    refresh,
    selectedPlugin,
    instances,
    busyInstanceId: instanceActions.busyInstanceId,
    onApplied: showConfigurations,
    onConfigurationRequired: (...args) => {
      instanceActions.editVersionPlan(...args)
      showDetail.value = false
    },
  })

  const installation = usePluginInstallation({
    onInstalled,
    onSourceSaved: detail.sourceSaved,
  })
  const updateCheck = usePluginUpdateCheck(credentials)

  async function refreshRelated(silent: boolean) {
    await Promise.all([
      refreshExtensions(silent),
      selectedPlugin.value && (showDetail.value || instanceActions.showInstance.value || instanceActions.busyInstanceId.value)
        ? detail.loadDetail(selectedPlugin.value.id, { silent })
        : undefined,
    ])
  }

  async function refresh(background = false, silent = false) {
    await Promise.all([
      catalog.refresh(background, silent),
      refreshRelated(silent),
    ])
  }

  async function openInstall() {
    if (await detail.loadInstallCredentials())
      installation.openInstall('upload')
  }

  async function upgradeCheckedPlugin(selection: PluginUpdateSelection) {
    if (await installation.installUpdate(selection))
      updateCheck.open.value = false
  }

  async function onInstalled({ artifact, defaultInstanceId, configurationRequired }: PluginArtifactMutationResponse, switchTarget?: PluginInstance) {
    const previous = selectedPlugin.value
    const target = previous && showDetail.value
      ? currentPluginInstance(previous)
      : undefined
    const [plugin] = await Promise.all([
      detail.loadDetail(artifact.metadata.pluginId, {
        resetSection: Boolean(defaultInstanceId),
      }),
      catalog.refresh(true),
      refreshExtensions(),
    ])
    if (!plugin)
      return
    if (switchTarget) {
      await versionActions.applyVersionSwitch(switchTarget, artifact)
      return
    }
    if (configurationRequired && defaultInstanceId) {
      const instance = instances.value.find(instance => instance.id === defaultInstanceId)
      if (instance) {
        instanceActions.openEditInstance(instance)
        return
      }
    }
    const current = currentPluginInstance(plugin)
    // 手动安装期间若实例消失或顺序变化，不向管理员提议切换另一个平台。
    if (!defaultInstanceId && current && current.id !== target?.id && plugin.artifacts.some(item => item.metadata.contributes.provider)) {
      detailSection.value = 'versions'
      showDetail.value = true
      return
    }
    if (current && current.artifactSha256 !== artifact.metadata.sha256) {
      versionActions.requestVersionSwitch(artifact)
      return
    }
    detailSection.value = 'configurations'
    showDetail.value = true
  }

  onMounted(() => void refresh())
  const uninstall = usePluginUninstall(() => refresh(true))

  return {
    ...installation,
    ...artifactActions,
    ...credentialActions,
    ...instanceActions,
    ...versionActions,
    updateCheck,
    upgradeCheckedPlugin,
    catalog,
    selectedPlugin,
    showDetail,
    detailSection,
    openInstall,
    openDetail: detail.openDetail,
    selectVersionInstance: detail.selectVersionInstance,
    withHistory: detail.withHistory,
    loadingHistory: detail.loadingHistory,
    uninstall,
    artifacts,
    instances,
    credentials,
    extensions,
    loading: catalog.loading,
    loadingInstall: detail.loadingInstall,
    loadingPluginId: detail.loadingPluginId,
    refresh,
  }
}
