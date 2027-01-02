import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { API_BASE_URL } from '../../constants'
import { adminRoutes } from '../../generated/admin'
import request, { requestOnce } from '../../request'

export * from './extensions'

export type PluginSourceEgress = Contract.PluginSourceEgress
export type PluginSource = Contract.PluginSource
export type PluginContribution = Contract.PluginContribution
export type PluginIconAsset = Contract.PluginArtifactIcon
export type PluginArtifactMetadata = Contract.PluginArtifactMetadata
export type PluginArtifact = Contract.PluginArtifact
export type PluginUpdateSource = Contract.PluginUpdateSource
export type PluginUpdateSourceBinding = Contract.PluginSourceBinding
export type PluginUpdatePolicy = PluginUpdateSourceBinding['policy']
export type PluginUpdateCheck = Contract.PluginUpdateCheck
export type DownloadPurpose = Contract.DownloadPurpose
export type PluginSourceCredential = Contract.SourceCredentialInfo
export type PluginSourceAuthentication = Contract.SourceAuthentication
export type CreatePluginSourceCredentialRequest = Contract.CreatePluginSourceCredentialBody
export type GithubReleaseQuery = Contract.GithubReleaseQuery
export type PluginReleaseAsset = Contract.ReleaseAsset
export type PluginRelease = Contract.PluginRelease
export type QueryPluginReleaseRequest = Contract.QueryPluginReleaseBody
export type RemotePluginLocation = Contract.RemotePluginLocation
export type InstallRemotePluginRequest = Contract.InstallRemotePluginBody
export type VerifyRemotePluginRequest = Contract.VerifyRemotePluginBody
export type VerifiedPluginArtifact = Contract.VerifiedPluginArtifact
export type PluginFailurePolicy = Contract.PluginFailurePolicy
export type PluginFrontendIdentityBinding = Contract.PluginFrontendIdentityBinding
export type PluginObserverEvent = NonNullable<PluginCapabilityBinding['event']>
export type PluginCapabilityBinding = Contract.PluginCapabilityBinding
export type PluginInstanceRuntimeStatus = Contract.PluginInstanceRuntimeStatus
export type PluginInstanceRuntimeFailure = Contract.PluginInstanceRuntimeFailure
export type PluginInstanceRuntimeLoad = Contract.PluginInstanceRuntimeLoad
export type PluginInstanceRuntime = Contract.PluginInstanceRuntime
export type PluginInstance = Contract.PluginInstance
export type PluginApiDeprecation = Contract.PluginApiDeprecation
export type PluginCompatibilityConfirmation = Contract.PluginCompatibilityConfirmation
// 编辑器复用完整的实例绑定，直接调用创建接口仍可省略带默认值的数组。
export type ConfigurePluginInstanceRequest = Omit<Contract.CreatePluginInstanceBody, 'bindings'> & Pick<PluginInstance, 'bindings'>
export type PluginMutationResponse = Contract.PluginMutationResponse
export type PluginArtifactMutationResponse = Contract.PluginArtifactMutationResponse
export type PluginRollbackPlan = Contract.GetPluginRollbackPlanResponse
export type PluginCatalogStatus = Contract.PluginCatalogStatus
export type PluginInstanceSummary = Contract.PluginInstanceSummary
export type PluginCatalogItem = Contract.PluginCatalogItem
export type PluginDetail = Contract.PluginDetail
export type PluginVersionPlan = Contract.GetPluginVersionPlanResponse

export function getPluginCatalog(params: Contract.GetPluginCatalogQuery, options: RequestOptions = {}) {
  return request<Contract.GetPluginCatalogResponse>({
    ...adminRoutes.get_plugin_catalog,
    params,
    ...options,
  })
}

export function getPluginDetail(pluginId: string, options: RequestOptions = {}) {
  return request<Contract.GetPluginDetailResponse>({
    ...adminRoutes.get_plugin_detail({ plugin_id: pluginId }),
    ...options,
  })
}

export function getPluginRuntime(options: RequestOptions = {}) {
  return request<Contract.GetPluginRuntimeResponse>({
    ...adminRoutes.get_plugin_runtime,
    ...options,
  })
}

export function getPluginArtifacts(params: Contract.GetPluginArtifactsQuery, options: RequestOptions = {}) {
  return request<Contract.GetPluginArtifactsResponse>({
    ...adminRoutes.get_plugin_artifacts,
    params,
    ...options,
  })
}

export function pluginArtifactIconPath(sha256: string, theme: Contract.GetPluginArtifactIconQuery['theme']) {
  const { url } = adminRoutes.get_plugin_artifact_icon({ sha256 })
  return `${API_BASE_URL}${url}?theme=${theme}`
}

export function uploadPluginArtifact(data: Contract.UploadPluginArtifactBody, params: Contract.UploadPluginArtifactQuery, options: RequestOptions = {}) {
  return request<Contract.UploadPluginArtifactResponse>({
    ...adminRoutes.upload_plugin_artifact,
    params,
    data,
    headers: {
      'Content-Type': 'application/octet-stream',
    },
    timeout: 120000,
    ...options,
  })
}

export function verifyUploadedPlugin(data: Contract.VerifyUploadedPluginBody, options: RequestOptions = {}) {
  return request<Contract.VerifyUploadedPluginResponse>({
    ...adminRoutes.verify_uploaded_plugin,
    data,
    headers: {
      'Content-Type': 'application/octet-stream',
    },
    timeout: 120000,
    ...options,
  })
}

export function installRemotePlugin(data: InstallRemotePluginRequest, options: RequestOptions = {}) {
  return request<Contract.InstallRemotePluginResponse>({
    ...adminRoutes.install_remote_plugin,
    data,
    timeout: 120000,
    ...options,
  })
}

export function acceptPluginArtifact(data: Contract.AcceptPluginArtifactBody, options: RequestOptions = {}) {
  return request<Contract.AcceptPluginArtifactResponse>({
    ...adminRoutes.accept_plugin_artifact,
    data,
    ...options,
  })
}

export function verifyRemotePlugin(data: Contract.VerifyRemotePluginBody, options: RequestOptions = {}) {
  return request<Contract.VerifyRemotePluginResponse>({
    ...adminRoutes.verify_remote_plugin,
    data,
    timeout: 120000,
    ...options,
  })
}

export function uninstallPlugin(data: Contract.UninstallPluginBody, options: RequestOptions = {}) {
  return requestOnce<void>({
    ...adminRoutes.uninstall_plugin,
    data,
    ...options,
  })
}

export function deletePluginArtifact(data: Contract.DeletePluginArtifactBody, options: RequestOptions = {}) {
  return request<void>({
    ...adminRoutes.delete_plugin_artifact,
    data,
    ...options,
  })
}

export function queryPluginRelease(data: Contract.QueryPluginReleaseBody, options: RequestOptions = {}) {
  return request<Contract.QueryPluginReleaseResponse>({
    ...adminRoutes.query_plugin_release,
    data,
    timeout: 30000,
    ...options,
  })
}

export function getPluginSourceCredentials(options: RequestOptions = {}) {
  return request<Contract.GetPluginSourceCredentialsResponse>({
    ...adminRoutes.get_plugin_source_credentials,
    ...options,
  })
}

export function createPluginSourceCredential(data: Contract.CreatePluginSourceCredentialBody, options: RequestOptions = {}) {
  return request<Contract.CreatePluginSourceCredentialResponse>({
    ...adminRoutes.create_plugin_source_credential,
    data,
    ...options,
  })
}

export function deletePluginSourceCredential(data: Contract.DeletePluginSourceCredentialBody, options: RequestOptions = {}) {
  return request<Contract.DeletePluginSourceCredentialResponse>({
    ...adminRoutes.delete_plugin_source_credential,
    data,
    ...options,
  })
}

export function getPluginUpdateSources(options: RequestOptions = {}) {
  return request<Contract.GetPluginUpdateSourcesResponse>({
    ...adminRoutes.get_plugin_update_sources,
    ...options,
  })
}

export function updatePluginSource(data: Contract.UpdatePluginSourceBody, options: RequestOptions = {}) {
  return request<Contract.UpdatePluginSourceResponse>({
    ...adminRoutes.update_plugin_source,
    data,
    ...options,
  })
}

export function checkPluginUpdate(data: Contract.CheckPluginUpdateBody, options: RequestOptions = {}) {
  return request<Contract.CheckPluginUpdateResponse>({
    ...adminRoutes.check_plugin_update,
    data,
    ...options,
  })
}

export function getPluginInstances(options: RequestOptions = {}) {
  return request<Contract.GetPluginInstancesResponse>({
    ...adminRoutes.get_plugin_instances,
    ...options,
  })
}

export function createPluginInstance(data: Contract.CreatePluginInstanceBody, options: RequestOptions = {}) {
  return requestOnce<Contract.CreatePluginInstanceResponse>({
    ...adminRoutes.create_plugin_instance,
    data,
    ...options,
  })
}

export function updatePluginInstance(data: Contract.UpdatePluginInstanceBody, options: RequestOptions = {}) {
  return requestOnce<Contract.UpdatePluginInstanceResponse>({
    ...adminRoutes.update_plugin_instance,
    data,
    ...options,
  })
}

export function getPluginRollbackPlan(data: Contract.GetPluginRollbackPlanQuery, options: RequestOptions = {}) {
  return request<Contract.GetPluginRollbackPlanResponse>({
    ...adminRoutes.get_plugin_rollback_plan,
    params: data,
    ...options,
  })
}

export function rollbackPluginInstance(data: Contract.RollbackPluginInstanceBody, options: RequestOptions = {}) {
  return request<Contract.RollbackPluginInstanceResponse>({
    ...adminRoutes.rollback_plugin_instance,
    data,
    ...options,
  })
}

export function disablePluginInstance(data: Contract.DisablePluginInstanceBody, options: RequestOptions = {}) {
  return request<Contract.DisablePluginInstanceResponse>({
    ...adminRoutes.disable_plugin_instance,
    data,
    ...options,
  })
}

export function deletePluginInstance(data: Contract.DeletePluginInstanceBody, options: RequestOptions = {}) {
  return request<Contract.DeletePluginInstanceResponse>({
    ...adminRoutes.delete_plugin_instance,
    data,
    ...options,
  })
}

export function getPluginVersionPlan(data: Contract.GetPluginVersionPlanQuery, options: RequestOptions = {}) {
  return request<Contract.GetPluginVersionPlanResponse>({
    ...adminRoutes.get_plugin_version_plan,
    params: data,
    ...options,
  })
}

export function switchPluginVersion(data: Contract.SwitchPluginVersionBody, options: RequestOptions = {}) {
  return request<Contract.SwitchPluginVersionResponse>({
    ...adminRoutes.switch_plugin_version,
    data,
    timeout: 120000,
    ...options,
  })
}
