<script setup lang="ts">
import type { InstalledPlugin } from '../utils/catalog'

import type { PluginArtifact, PluginInstance, PluginManagementView } from '@/api'
import { ZButton, ZDialog, ZEmpty, ZFormItem, ZIconButton, ZSegmented, ZSelect, ZTag } from '@codex-proxy/ui'
import { Download, ExternalLink, History, Layers, Play, Plus, Power, RefreshCw, Settings2, Trash2 } from '@lucide/vue'
import { computed, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { RouterLink } from 'vue-router'
import { usePluginPreload } from '@/composables/usePluginPreload'
import { pluginPageLocation } from '@/router/plugin'
import { dialogBusyProps } from '@/utils/dialog'
import { PLUGIN_STATUS_LABELS } from '../constants'
import { configurationStatus, currentPluginInstance, hasPluginSettings, pluginInstanceLabel, pluginStatusType } from '../utils/catalog'
import { artifactForInstance } from '../utils/model'
import PluginConfigurationSummary from './PluginConfigurationSummary.vue'
import PluginHelpPopover from './PluginHelpPopover.vue'
import PluginLegacyConfigurations from './PluginLegacyConfigurations.vue'
import PluginRuntimeLoad from './PluginRuntimeLoad.vue'
import PluginStatusNotice from './PluginStatusNotice.vue'
import PluginVersionsPanel from './PluginVersionsPanel.vue'

const props = defineProps<{ plugin: InstalledPlugin | null, views: PluginManagementView[], saving: boolean, loadingHistory: boolean }>()

defineEmits<{
  accept: [artifact: PluginArtifact]
  create: [artifact: PluginArtifact]
  edit: [instance: PluginInstance]
  enable: [instance: PluginInstance]
  disable: [instance: PluginInstance]
  deleteConfiguration: [instance: PluginInstance]
  deleteVersion: [artifact: PluginArtifact]
  rollback: [instance: PluginInstance]
  installVersion: []
  selectVersionInstance: [id: string | undefined]
  checkUpdate: []
  switchVersion: [artifact: PluginArtifact]
  uninstall: []
}>()

const preload = usePluginPreload()
const { t } = useI18n({ useScope: 'global' })

const busy = computed(() => props.saving || props.loadingHistory)
const open = defineModel<boolean>({ required: true })
const section = defineModel<'configurations' | 'versions'>('section', { required: true })
let navigateAfterClose: (() => void) | undefined

function openPluginPage(navigate: () => void) {
  navigateAfterClose = navigate
  open.value = false
}

function finishClose() {
  navigateAfterClose?.()
  navigateAfterClose = undefined
}

const sections = computed(() => ([
  {
    label: t('navigation.overview'),
    value: 'configurations',
    icon: Settings2,
  },
  {
    label: t('plugins.details.version'),
    value: 'versions',
    icon: Layers,
  },
]))
const configurations = computed(() => {
  const plugin = props.plugin
  return plugin?.configurations.map(instance => ({
    instance,
    label: pluginInstanceLabel(instance, plugin.configurations),
    artifact: artifactForInstance(instance, plugin.artifacts),
  })) ?? []
})
// 按实例优先级选择已使用的平台版本，加载版本历史不能改变新增实例的目标。
const providerArtifact = computed(() => configurations.value.find(({ artifact }) =>
  artifact?.acceptedAt && artifact.metadata.contributes.provider,
)?.artifact)
const visibleConfigurations = computed(() => providerArtifact.value
  ? configurations.value
  : configurations.value.slice(0, 1))
const showVersionTarget = computed(() => Boolean(providerArtifact.value) && configurations.value.length > 1)
const versionTargets = computed(() => configurations.value.map(({ instance, label, artifact }) => ({
  label,
  description: artifact?.metadata.version,
  value: instance.id,
  disabled: !artifact,
})))
const acceptedArtifact = computed(() => props.plugin?.artifacts.find(artifact => artifact.acceptedAt) ?? null)
const viewByInstance = computed(() => new Map(props.views.map(view => [view.target.instanceId, view])))
function configurationNotes(instance: PluginInstance) {
  const notes: string[] = []
  if (configurationStatus(instance) === 'pending')
    notes.push(t('plugins.details.pendingDescription'))
  if (configurationStatus(instance) === 'unconfigured')
    notes.push(t('plugins.details.requiredConfiguration'))
  if (configurationStatus(instance) === 'unknown')
    notes.push(t('plugins.status.unknownDescription'))
  if (instance.runtime.drainingRevisions.length)
    notes.push(t('plugins.details.versionInUse'))
  return notes
}
watch(open, (value) => {
  if (value)
    navigateAfterClose = undefined
})
</script>

<template>
  <ZDialog v-model="open" :title="plugin?.artifact.metadata.displayName ?? t('plugins.details.pluginDetails')" :description="plugin?.artifact.metadata.description" width="42rem" v-bind="dialogBusyProps(saving)" @closed="finishClose">
    <div v-if="plugin" class="grid gap-5">
      <div class="flex flex-wrap items-center gap-3">
        <ZSegmented v-model="section" :options="sections" :aria-label="t('plugins.details.pluginDetailsSection')" />
        <div class="ml-auto flex items-center gap-2">
          <ZIconButton v-if="providerArtifact && section === 'configurations'" :aria-label="t('plugins.instances.add')" :disabled="busy" @click="$emit('create', providerArtifact)">
            <Plus class="size-5" />
          </ZIconButton>
          <template v-if="plugin.artifact.source.kind !== 'builtin' && (!showVersionTarget || section === 'versions')">
            <ZIconButton v-if="plugin.source?.source.kind === 'github' || plugin.source?.source.kind === 'url'" :aria-label="t('systemUpdate.actions.check')" :disabled="busy" @click="$emit('checkUpdate')">
              <RefreshCw class="size-4" />
            </ZIconButton>
            <ZIconButton :aria-label="t('plugins.details.manualInstallationVersion')" :disabled="busy" @click="$emit('installVersion')">
              <Download class="size-5" />
            </ZIconButton>
          </template>
        </div>
      </div>
      <ZFormItem v-if="section === 'versions' && showVersionTarget" :label="t('plugins.instances.versionTarget')">
        <ZSelect
          :model-value="currentPluginInstance(plugin)?.id"
          :aria-label="t('plugins.instances.versionTarget')"
          :options="versionTargets"
          :disabled="busy"
          class="w-full"
          @update:model-value="$emit('selectVersionInstance', $event)"
        />
      </ZFormItem>
      <template v-if="section === 'configurations'">
        <ZEmpty v-if="!plugin.configurations.length" :title="acceptedArtifact ? t('plugins.details.pluginHasNotBeenInitialized') : t('plugins.details.pluginIsNotInstalled')" size="small" surface="inset" />
        <article v-for="{ instance, label, artifact } in visibleConfigurations" :key="instance.id" :aria-label="label" class="grid content-between gap-3 rounded-z bg-z-fill-alter p-4" :class="{ 'min-h-36': !providerArtifact }">
          <div class="flex flex-wrap items-center gap-2">
            <strong class="min-w-0 flex-1 wrap-anywhere text-z-sm">{{ providerArtifact ? label : t('plugins.catalog.currentVersion') }}</strong>
            <ZTag>{{ artifact?.metadata.version ?? t('plugins.details.versionNotAvailable') }}</ZTag>
            <PluginStatusNotice :instance="instance" />
            <ZTag v-if="!['failed', 'incompatible'].includes(configurationStatus(instance))" :type="pluginStatusType(configurationStatus(instance))">
              {{ PLUGIN_STATUS_LABELS[configurationStatus(instance)] }}
            </ZTag>
            <PluginHelpPopover v-if="configurationNotes(instance).length" :label="t('plugins.details.configurationStatusOf', { name: instance.name })">
              <p v-for="note in configurationNotes(instance)" :key="note">
                {{ note }}
              </p>
            </PluginHelpPopover>
          </div>
          <PluginConfigurationSummary
            :instance="instance"
            :metadata="artifact?.metadata"
            :show-command="configurationStatus(instance) === 'enabled' && Boolean(artifact?.metadata.contributes.command_line)"
          />
          <PluginRuntimeLoad v-if="instance.runtime.load" :load="instance.runtime.load" :revision="instance.runtime.actualRevision" />
          <div class="flex flex-wrap items-center justify-end gap-2">
            <template v-if="configurationStatus(instance) === 'enabled'">
              <RouterLink v-for="page in viewByInstance.get(instance.id)?.pages ?? []" :key="page.id" v-slot="{ href, navigate }" :to="pluginPageLocation(viewByInstance.get(instance.id)!, page)" custom>
                <a
                  v-if="viewByInstance.get(instance.id)!.pages.length > 1"
                  v-bind="preload(viewByInstance.get(instance.id))"
                  :href="href"
                  class="inline-flex min-w-0 items-center gap-1 text-z-sm text-z-primary-text no-underline hover:underline"
                  @click.left.exact.prevent="openPluginPage(navigate)"
                >
                  <span class="truncate">{{ page.title }}</span>
                  <ExternalLink class="size-3.5 shrink-0" aria-hidden="true" />
                </a>
                <ZIconButton v-else v-bind="preload(viewByInstance.get(instance.id))" tag="a" :href="href" :aria-label="page.title" size="small" @click.left.exact.prevent="openPluginPage(navigate)">
                  <ExternalLink class="size-4" />
                </ZIconButton>
              </RouterLink>
            </template>
            <ZIconButton v-if="instance.configurationRequired || (artifact && hasPluginSettings(artifact))" size="small" :aria-label="t('plugins.details.settings')" :disabled="busy" @click="$emit('edit', instance)">
              <Settings2 class="size-4" />
            </ZIconButton>
            <ZIconButton v-if="['failed', 'incompatible'].includes(configurationStatus(instance))" :aria-label="t('plugins.details.restart')" size="small" :disabled="busy || Boolean(instance.loadError)" @click="$emit('enable', instance)">
              <RefreshCw class="size-4" />
            </ZIconButton>
            <ZIconButton v-if="instance.enabled" :aria-label="t('plugins.details.deactivate')" size="small" :disabled="busy" @click="$emit('disable', instance)">
              <Power class="size-4" />
            </ZIconButton>
            <ZIconButton v-else :aria-label="instance.configurationRequired ? t('plugins.details.completeSetupAndEnable') : t('common.actions.enable')" size="small" :disabled="busy || Boolean(instance.loadError)" @click="$emit('enable', instance)">
              <Play class="size-4" />
            </ZIconButton>
            <ZIconButton v-if="plugin.versionCount > 1" :aria-label="t('plugins.details.fallbackVersion')" size="small" type="default" :disabled="busy" @click="$emit('rollback', instance)">
              <History class="size-4" />
            </ZIconButton>
            <ZIconButton v-if="providerArtifact && !instance.enabled && configurations.length > 1" :aria-label="t('plugins.management.deletePluginConfiguration')" size="small" class="group" :disabled="busy" @click="$emit('deleteConfiguration', instance)">
              <Trash2 class="size-4 text-z-error-text group-disabled:text-z-text-disabled" />
            </ZIconButton>
          </div>
        </article>
        <PluginLegacyConfigurations
          v-if="!providerArtifact"
          :instances="plugin.configurations.slice(1)"
          :artifacts="plugin.artifacts"
          :busy="busy"
          @edit="$emit('edit', $event)"
          @enable="$emit('enable', $event)"
          @disable="$emit('disable', $event)"
          @delete="$emit('deleteConfiguration', $event)"
        />
      </template>
      <ZEmpty v-else-if="plugin.artifacts.length !== plugin.versionCount" :title="t('plugins.catalog.loading')" surface="none" role="status" aria-busy="true" />
      <PluginVersionsPanel v-else :plugin="plugin" :busy="busy" @accept="$emit('accept', $event)" @switch-version="$emit('switchVersion', $event)" @delete-version="$emit('deleteVersion', $event)" />
    </div>
    <template #footer>
      <ZButton v-if="plugin && !plugin.hasBuiltin" type="danger" plain :disabled="busy" @click="$emit('uninstall')">
        {{ t('plugins.details.uninstallPlugin') }}
      </ZButton>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
