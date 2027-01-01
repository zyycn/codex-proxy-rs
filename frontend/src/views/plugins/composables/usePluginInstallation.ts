import type { InstalledPlugin } from '../utils/catalog'
import type { PluginInstallMode, PluginInstallSelection } from '../utils/model'
import type { PluginUpdateSelection } from './usePluginUpdateCheck'
import type { PluginArtifact, PluginArtifactMutationResponse, PluginInstance, PluginRelease, PluginUpdateSourceBinding, QueryPluginReleaseRequest, VerifiedPluginArtifact } from '@/api'
import { isEqual } from 'es-toolkit'
import { shallowRef, watch } from 'vue'
import { acceptPluginArtifact, getPluginDetail, getPluginUpdateSources, installRemotePlugin, queryPluginRelease, updatePluginSource, uploadPluginArtifact, verifyRemotePlugin, verifyUploadedPlugin } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { notifyPluginError } from '../utils/actions'
import { pluginInstallSelectionKey } from '../utils/model'

interface InstallationContext {
  onInstalled: (result: PluginArtifactMutationResponse, switchTarget?: PluginInstance) => Promise<void>
  onSourceSaved: (source: PluginUpdateSourceBinding) => void
}

export function usePluginInstallation({ onInstalled, onSourceSaved }: InstallationContext) {
  const showInstall = shallowRef(false)
  const installMode = shallowRef<PluginInstallMode>('upload')
  const updateSource = shallowRef<PluginUpdateSourceBinding | null>(null)
  const updateSelection = shallowRef<PluginUpdateSelection | null>(null)
  const acceptanceArtifact = shallowRef<PluginArtifact | null>(null)
  const release = shallowRef<PluginRelease | null>(null)
  const action = useAsyncAction({
    errorText: false,
    onError: error => notifyPluginError(acceptanceArtifact.value?.acceptedAt
      ? t('plugins.installation.initializationFailed')
      : t('plugins.installation.pluginInstallationFailed'), error),
  })
  const installing = action.loading
  const releaseQuery = useRequestState(error => notifyPluginError(t('plugins.installation.githubReleaseQueryFailed'), error))
  const verification = useRequestState(error => notifyPluginError(t('plugins.installation.verificationFailed'), error))
  const verifiedArtifact = shallowRef<{ requestKey: string | File, artifact: VerifiedPluginArtifact, previouslyInstalled: boolean } | null>(null)

  function openInstall(mode: PluginInstallMode) {
    resetArtifactVerification()
    resetReleaseQuery()
    installMode.value = mode
    updateSource.value = null
    updateSelection.value = null
    acceptanceArtifact.value = null
    showInstall.value = true
  }

  function openAcceptance(artifact: PluginArtifact) {
    resetArtifactVerification()
    resetReleaseQuery()
    updateSource.value = null
    updateSelection.value = null
    acceptanceArtifact.value = artifact
    showInstall.value = true
  }

  function openVersionInstall(plugin: InstalledPlugin) {
    const source = plugin.source
    if (!source || source.source.kind === 'builtin') {
      ZNotification.warning({
        message: t('plugins.installation.noSource'),
      })
      return
    }
    openInstall(source.source.kind)
    updateSource.value = source
  }

  function changeInstallMode(mode: PluginInstallMode) {
    resetArtifactVerification()
    resetReleaseQuery()
    installMode.value = mode
  }

  function openCheckedUpdate(selection: PluginUpdateSelection) {
    const kind = selection.binding.source.kind
    if (kind !== 'github' && kind !== 'url')
      return
    openInstall(kind)
    updateSource.value = selection.binding
    updateSelection.value = selection
  }

  async function saveInstallSource(source: PluginUpdateSourceBinding) {
    const previous = updateSource.value
    if (!previous || previous.pluginId !== source.pluginId)
      return false
    const result = await action.run(async () => {
      const current = (await getPluginUpdateSources({ silent: true })).find(value => value.pluginId === source.pluginId)
      if (!isEqual(current, previous))
        throw new Error(t('plugins.installation.sourceChanged'))
      await updatePluginSource(source, { silent: true })
      updateSource.value = source
      onSourceSaved(source)
      return true
    }, {
      onError: error => notifyPluginError(t('plugins.installation.sourceSaveFailed'), error),
    })
    return result === true
  }

  function resetReleaseQuery() {
    releaseQuery.invalidate()
    release.value = null
  }

  async function queryRelease(request: QueryPluginReleaseRequest) {
    const id = releaseQuery.start()
    release.value = null
    try {
      const result = await queryPluginRelease(request, { signal: releaseQuery.signal, silent: true })
      if (releaseQuery.isCurrent(id))
        release.value = result
    }
    catch (error) {
      releaseQuery.fail(id, error)
    }
    finally {
      releaseQuery.finish(id)
    }
  }

  function installationMessage(result: PluginArtifactMutationResponse) {
    if (result.configurationRequired)
      return t('plugins.installation.installedNeedsConfiguration')
    if (result.defaultInstanceId && acceptanceArtifact.value?.acceptedAt)
      return t('plugins.installation.initialized')
    return result.defaultInstanceId
      ? t('plugins.installation.preparing')
      : t('plugins.installation.pluginVersionInstalled')
  }

  function finishInstallation(result: PluginArtifactMutationResponse) {
    showInstall.value = false
    ZNotification.success({
      message: installationMessage(result),
    })
    return onInstalled(result)
  }

  async function installArtifact(request: PluginInstallSelection) {
    const verified = verifiedArtifact.value
    if (!verified || verified.requestKey !== pluginInstallSelectionKey(request)) {
      ZNotification.warning({
        message: t('plugins.installation.verificationRequired'),
      })
      return
    }
    const result = await action.run(async () => {
      const { pluginId, version, sha256 } = verified.artifact.metadata
      if (request instanceof File) {
        return uploadPluginArtifact(request, { sha256 }, { silent: true })
      }
      else {
        return installRemotePlugin({
          pluginId,
          version,
          credentialIds: request.credentialIds,
          outboundProxyId: request.outboundProxyId,
          location: { ...request.location, sha256 },
        }, { silent: true })
      }
    })
    if (result)
      await finishInstallation(result)
  }

  async function installUpdate(selection: PluginUpdateSelection) {
    const { artifact, request, instance, binding } = selection
    if (!artifact || !request || !instance)
      return false
    const completed = await action.run(async () => {
      const latest = (await getPluginUpdateSources({ silent: true })).find(value => value.pluginId === binding.pluginId)
      if (!isEqual(binding, latest))
        throw new Error(t('plugins.installation.updateSourceChanged'))
      const { pluginId, version, sha256 } = artifact.metadata
      const result = await installRemotePlugin({
        pluginId,
        version,
        credentialIds: request.credentialIds,
        outboundProxyId: request.outboundProxyId,
        location: { ...request.location, sha256 },
      }, { silent: true })
      // 使用检查时的实例 revision，避免下载期间的设置变更被升级覆盖。
      await onInstalled(result, instance)
      return true
    }, {
      onError: error => notifyPluginError(t('plugins.installation.pluginUpgradeFailed'), error),
    })
    return completed === true
  }

  async function acceptArtifact(artifact: PluginArtifact) {
    if (acceptanceArtifact.value?.metadata.sha256 !== artifact.metadata.sha256) {
      ZNotification.warning({
        message: t('plugins.installation.versionRequired'),
      })
      return
    }
    const result = await action.run(() => acceptPluginArtifact({ sha256: artifact.metadata.sha256 }, { silent: true }))
    if (result)
      await finishInstallation(result)
  }

  function resetArtifactVerification() {
    verification.invalidate()
    verifiedArtifact.value = null
  }

  async function verifyArtifact(request: PluginInstallSelection) {
    const id = verification.start()
    verifiedArtifact.value = null
    try {
      const options = { signal: verification.signal, silent: true }
      const artifact = request instanceof File
        ? await verifyUploadedPlugin(request, options)
        : await verifyRemotePlugin(request, options)
      if (!verification.isCurrent(id))
        return
      if (updateSource.value && artifact.metadata.pluginId !== updateSource.value.pluginId)
        throw new Error(t('plugins.installation.packageMismatch'))
      const previouslyInstalled = !updateSource.value && Boolean((await getPluginDetail(artifact.metadata.pluginId, options))?.artifacts.some(item => item.acceptedAt))
      if (!verification.isCurrent(id))
        return
      verifiedArtifact.value = {
        previouslyInstalled,
        requestKey: pluginInstallSelectionKey(request),
        artifact,
      }
    }
    catch (error) {
      verification.fail(id, error)
    }
    finally {
      verification.finish(id)
    }
  }

  watch(showInstall, (open) => {
    if (!open) {
      releaseQuery.invalidate({ resetLoading: false })
      verification.invalidate({ resetLoading: false })
    }
  }, { flush: 'sync' })

  return {
    showInstall,
    installMode,
    updateSource,
    updateSelection,
    openCheckedUpdate,
    acceptanceArtifact,
    openAcceptance,
    openVersionInstall,
    changeInstallMode,
    saveInstallSource,
    release,
    installing,
    queryingRelease: releaseQuery.loading,
    verifiedArtifact,
    verifyingArtifact: verification.loading,
    verifyArtifact,
    resetArtifactVerification,
    openInstall,
    resetReleaseQuery,
    queryRelease,
    installArtifact,
    installUpdate,
    acceptArtifact,
  }
}
