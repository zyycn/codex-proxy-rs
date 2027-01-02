import type { Ref } from 'vue'
import type { PluginRefreshContext } from '../utils/actions'
import type { ConfigurePluginInstanceRequest, PluginArtifact, PluginCompatibilityConfirmation, PluginInstance, PluginVersionPlan } from '@/api'
import { shallowRef } from 'vue'
import { createPluginInstance, deletePluginInstance, disablePluginInstance, getPluginDetail, getPluginVersionPlan, updatePluginInstance } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { generateRequestId } from '@/utils/operation'
import { checkInstanceRemoval, instanceRemovalBlocked, notifyPluginError } from '../utils/actions'
import { configurationStatus } from '../utils/catalog'
import { artifactForInstance, hasInvalidFailurePolicy } from '../utils/model'

interface InstanceContext extends PluginRefreshContext {
  artifacts: Ref<PluginArtifact[]>
  onSaved: () => void
}

export function usePluginInstances({ artifacts, refresh, onSaved }: InstanceContext) {
  const configurationArtifact = shallowRef<PluginArtifact | null>(null)
  const showInstance = shallowRef(false)
  const configurationDraft = shallowRef<PluginVersionPlan | null>(null)
  const configurationError = shallowRef('')
  const editingInstance = shallowRef<PluginInstance | null>(null)
  const action = useAsyncAction({
    errorText: false,
    onError: error => notifyPluginError(t('plugins.instances.saveFailed'), error),
  })
  const savingInstance = action.loading
  const pendingEnable = shallowRef<{
    request: ConfigurePluginInstanceRequest
    compatibilityWarning: string | null
    compatibilityConfirmation: PluginCompatibilityConfirmation | null
    instanceId: string
    artifact: PluginArtifact
    replacements: (Pick<PluginInstance, 'id' | 'name' | 'revision'> & { version?: string })[]
  } | null>(null)
  const showEnableConfirmation = shallowRef(false)
  const showInstanceDelete = shallowRef(false)
  const pendingDeleteInstance = shallowRef<PluginInstance | null>(null)
  const busyInstanceId = shallowRef('')
  let creationId: string

  function openCreateInstance(artifact: PluginArtifact) {
    creationId = generateRequestId()
    openConfiguration(artifact, null)
  }

  function openEditInstance(instance: PluginInstance) {
    openConfiguration(artifactForInstance(instance, artifacts.value) ?? null, instance)
  }

  function openConfiguration(artifact: PluginArtifact | null, instance: PluginInstance | null) {
    configurationDraft.value = null
    configurationError.value = ''
    configurationArtifact.value = artifact
    editingInstance.value = instance
    showInstance.value = true
  }

  async function saveInstance(request: ConfigurePluginInstanceRequest) {
    if (savingInstance.value || showEnableConfirmation.value)
      return
    const instance = editingInstance.value
    const result = await action.run(async () => {
      if (!instance) {
        // 新实例单独保存，启用前仍须核对版本、兼容性和冲突范围。
        await createPluginInstance({ ...request, creationId, enabled: false }, { silent: true })
        await instanceSaved(t('plugins.instances.created'))
        return true
      }
      const input = { ...request, expectedRevision: configurationDraft.value?.instanceRevision ?? instance.revision }
      if (request.enabled) {
        const pending = await prepareInstanceEnable(input, instance.id)
        if (pending.replacements.length || pending.compatibilityWarning) {
          pendingEnable.value = pending
          showEnableConfirmation.value = true
          return true
        }
      }
      await persistInstance(input, instance.id)
      return true
    })
    if (!result)
      await refresh(true, true)
  }

  async function prepareInstanceEnable(request: ConfigurePluginInstanceRequest, instanceId: string) {
    // 启用入口共用确认快照，不自动停用确认后出现或修改的配置。
    const artifact = [configurationArtifact.value, ...artifacts.value].find(value => value?.metadata.sha256 === request.artifactSha256)
    if (!artifact)
      throw new Error(t('plugins.instances.versionMissing'))
    const [detail, plan] = await Promise.all([
      getPluginDetail(artifact.metadata.pluginId, { silent: true }),
      getPluginVersionPlan({ id: instanceId, artifactSha256: request.artifactSha256 }, { silent: true }),
    ])
    if (plan.instanceRevision !== request.expectedRevision || (plan.compatibilityWarning && !plan.compatibilityConfirmation))
      throw new Error(t('plugins.configuration.stale'))
    if (plan.loadError)
      throw new Error(plan.loadError)
    if (!detail)
      throw new Error(t('plugins.instances.versionMissing'))
    const replacements = detail.configurations.flatMap((current) => {
      if (!current.enabled || current.id === instanceId)
        return []
      const other = artifactForInstance(current, detail.artifacts)
      // 两端都是平台实例时可并行。平台标识冲突由宿主拒绝，不能代为停用。
      if (artifact.metadata.contributes.provider && other?.metadata.contributes.provider)
        return []
      return [
        {
          id: current.id,
          name: current.name,
          revision: current.revision,
          version: other?.metadata.version,
        },
      ]
    })
    return {
      request,
      compatibilityWarning: plan.compatibilityWarning,
      compatibilityConfirmation: plan.compatibilityConfirmation,
      instanceId,
      artifact,
      replacements,
    }
  }

  async function requestInstanceEnable(instance: PluginInstance) {
    if (instance.loadError) {
      ZNotification.error({
        message: notificationMessage(t('plugins.instances.loadFailed'), instance.loadError),
      })
      return
    }
    if ((instance.enabled && !['failed', 'incompatible'].includes(configurationStatus(instance))) || savingInstance.value || showEnableConfirmation.value)
      return
    if (instance.configurationRequired || instance.bindings.some(hasInvalidFailurePolicy)) {
      openEditInstance(instance)
      return
    }
    const result = await action.run(async () => {
      // 不传 secrets，沿用已保存密钥，不读取或回填明文。
      const pending = await prepareInstanceEnable({
        expectedRevision: instance.revision,
        name: instance.name,
        artifactSha256: instance.artifactSha256,
        enabled: true,
        configuration: instance.configuration,
        bindings: instance.bindings,
      }, instance.id)
      if (pending.replacements.length || pending.compatibilityWarning) {
        pendingEnable.value = pending
        showEnableConfirmation.value = true
      }
      else {
        await persistInstance(pending.request, instance.id)
      }
      return true
    }, {
      onError: error => notifyPluginError(t('plugins.instances.loadFailed'), error),
    })
    if (!result)
      await refresh(true, true)
  }

  async function confirmInstanceEnable() {
    const pending = pendingEnable.value
    if (!showEnableConfirmation.value || !pending || savingInstance.value)
      return
    const result = await action.run(async () => {
      await persistInstance({
        ...pending.request,
        compatibilityConfirmation: pending.compatibilityConfirmation ?? undefined,
        replaceInstances: pending.replacements.map(instance => ({ id: instance.id, expectedRevision: instance.revision })),
      }, pending.instanceId)
      return true
    }, {
      onError: error => notifyPluginError(t('plugins.instances.configurationEnablementFailed'), error),
    })
    // 失败后保留编辑草稿或已保存配置，再次提交需重新读取并确认停用范围。
    showEnableConfirmation.value = false
    if (!result)
      await refresh(true, true)
  }

  async function persistInstance(request: ConfigurePluginInstanceRequest, instanceId: string) {
    await updatePluginInstance({ id: instanceId, instance: request }, { silent: true })
    await instanceSaved(request.replaceInstances?.length
      ? t('plugins.instances.switchedCurrentConfiguration')
      : request.enabled
        ? t('plugins.instances.pluginSettingsApplied')
        : t('plugins.instances.savedDisabled'))
  }

  async function instanceSaved(message: string) {
    showEnableConfirmation.value = false
    ZNotification.success({ message })
    await refresh(true)
    showInstance.value = false
    onSaved()
  }

  async function requestInstanceDisable(instance: PluginInstance) {
    if (busyInstanceId.value)
      return
    busyInstanceId.value = instance.id
    try {
      await disablePluginInstance({ id: instance.id }, { silent: true })
      ZNotification.success({
        message: t('plugins.instances.pluginDisabled'),
      })
      await refresh(true)
    }
    catch (error) {
      notifyPluginError(t('plugins.instances.pluginDeactivationFailed'), error)
    }
    finally {
      busyInstanceId.value = ''
    }
  }

  function requestInstanceDelete(instance: PluginInstance) {
    pendingDeleteInstance.value = instance
    showInstanceDelete.value = true
  }

  async function confirmInstanceDelete() {
    const instance = pendingDeleteInstance.value
    if (!instance || busyInstanceId.value || instanceRemovalBlocked(instance))
      return
    busyInstanceId.value = instance.id
    const artifact = artifactForInstance(instance, artifacts.value)
    try {
      if (!artifact)
        throw new Error(t('plugins.instances.versionMissing'))
      if (artifact.metadata.contributes.provider) {
        const detail = await getPluginDetail(artifact.metadata.pluginId, { silent: true })
        const current = detail?.configurations.find(value => value.id === instance.id)
        if (!current || current.enabled)
          throw new Error(t('plugins.configuration.stale'))
        checkInstanceRemoval(instance, current)
      }
      await deletePluginInstance({ id: instance.id }, { silent: true })
      showInstanceDelete.value = false
      ZNotification.success({
        message: t('plugins.instances.deleted'),
      })
      await refresh(true)
    }
    catch (error) {
      if (!artifact || artifact.metadata.contributes.provider) {
        showInstanceDelete.value = false
        await refresh(true, true)
      }
      notifyPluginError(t('plugins.instances.pluginInstanceDeletionFailed'), error)
    }
    finally {
      busyInstanceId.value = ''
    }
  }

  function editVersionPlan(instance: PluginInstance, artifact: PluginArtifact, plan: PluginVersionPlan, error: string) {
    configurationArtifact.value = artifact
    configurationDraft.value = plan
    configurationError.value = error
    editingInstance.value = instance
    showInstance.value = true
  }

  return {
    configurationArtifact,
    configurationDraft,
    configurationError,
    showInstance,
    editingInstance,
    savingInstance,
    pendingEnable,
    showEnableConfirmation,
    busyInstanceId,
    showInstanceDelete,
    pendingDeleteInstance,
    openCreateInstance,
    openEditInstance,
    saveInstance,
    requestInstanceEnable,
    confirmInstanceEnable,
    requestInstanceDisable,
    requestInstanceDelete,
    confirmInstanceDelete,
    editVersionPlan,
  }
}
