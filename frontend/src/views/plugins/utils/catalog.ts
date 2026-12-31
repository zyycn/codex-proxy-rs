import type { PluginArtifact, PluginCatalogStatus, PluginDetail, PluginInstance, PluginInstanceSummary, PluginUpdateSourceBinding } from '@/api'
import { shortPluginInstanceId } from '@/router/plugin'
import { pluginRequestBindingEntries } from './model'

export interface InstalledPlugin extends PluginDetail {
  id: string
  versionInstanceId?: string
  artifact: PluginArtifact
  source?: PluginUpdateSourceBinding
}

export function configurationStatus(instance: PluginInstanceSummary): PluginCatalogStatus {
  if (instance.runtime.failure?.code === 'version_incompatible')
    return 'incompatible'
  if (instance.loadError)
    return 'failed'
  if (instance.configurationRequired)
    return 'unconfigured'
  if (!instance.enabled)
    return 'disabled'
  if (instance.runtime.status === 'unknown')
    return 'unknown'
  if (['blocked', 'preparation_failed', 'faulted'].includes(instance.runtime.status))
    return 'failed'
  return instance.runtime.status === 'running'
    ? 'enabled'
    : 'pending'
}

export function pluginStatusType(status: PluginCatalogStatus) {
  if (status === 'enabled')
    return 'success' as const
  if (status === 'failed')
    return 'danger' as const
  if (status === 'incompatible' || status === 'pending' || status === 'unconfigured' || status === 'unaccepted')
    return 'warning' as const
  return 'default' as const
}

export function currentPluginInstance(plugin: Pick<InstalledPlugin, 'configurations' | 'versionInstanceId'>): PluginInstance | undefined {
  return plugin.versionInstanceId
    ? plugin.configurations.find(instance => instance.id === plugin.versionInstanceId)
    : plugin.configurations[0]
}

export function pluginInstanceLabel(instance: PluginInstance, configurations: PluginInstance[]) {
  return configurations.some(value => value.id !== instance.id && value.name === instance.name)
    ? `${instance.name} · ${shortPluginInstanceId(instance.id)}`
    : instance.name
}

export function hasPluginParameters(artifact: PluginArtifact): boolean {
  const schema = artifact.metadata.configurationSchema
  return Boolean(artifact.metadata.secretFields.length
    || Object.keys((schema.properties ?? {}) as Record<string, unknown>).length
    || schema.additionalProperties !== false)
}

export function hasPluginSettings(artifact: PluginArtifact): boolean {
  return hasPluginParameters(artifact)
    || Boolean(artifact.metadata.contributes.frontend_authentication)
    || pluginRequestBindingEntries(artifact.metadata).length > 0
}
