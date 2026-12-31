<script setup lang="ts">
import { ZCheckbox, ZConfirmDialog, ZIconButton, ZPageHeader, ZTabPane, ZTabs } from '@codex-proxy/ui'
import { Download, PackageOpen, PanelsTopLeft, RefreshCw } from '@lucide/vue'
import { shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import PluginCatalogPanel from './components/PluginCatalogPanel.vue'
import PluginConfigurationModal from './components/PluginConfigurationModal.vue'
import PluginDetailModal from './components/PluginDetailModal.vue'
import PluginEnableModal from './components/PluginEnableModal.vue'
import PluginExtensionsPanel from './components/PluginExtensionsPanel.vue'
import PluginHelpPopover from './components/PluginHelpPopover.vue'
import PluginInstallModal from './components/PluginInstallModal.vue'
import PluginRemovalImpact from './components/PluginRemovalImpact.vue'
import PluginRollbackModal from './components/PluginRollbackModal.vue'
import PluginUpdateCheckModal from './components/PluginUpdateCheckModal.vue'
import { usePluginManagement } from './composables/usePluginManagement'
import { providerRemovalBlocked } from './utils/actions'
import { pluginInstanceLabel } from './utils/catalog'

const { t } = useI18n({ useScope: 'global' })

const activeTab = shallowRef<'artifacts' | 'extensions'>('artifacts')
const management = usePluginManagement()
</script>

<template>
  <div class="flex h-page min-h-0 w-full flex-none! flex-col gap-3 overflow-hidden">
    <ZPageHeader :title="t('navigation.plugins')" :description="t('plugins.management.description')" />

    <ZTabs v-model="activeTab" type="card" class="flex-1" :aria-label="t('plugins.management.tabsLabel')">
      <template #actions>
        <div class="flex shrink-0 items-center gap-1">
          <ZIconButton :aria-label="t('plugins.installation.installPlugin')" :loading="management.loadingInstall.value" @click="management.openInstall()">
            <Download class="size-5" />
          </ZIconButton>
          <ZIconButton :aria-label="t('plugins.management.refresh')" :loading="management.loading.value" @click="management.refresh()">
            <template #loading>
              <RefreshCw class="size-4.5 animate-spin motion-reduce:animate-none" />
            </template>
            <RefreshCw class="size-4.5" />
          </ZIconButton>
        </div>
      </template>
      <ZTabPane name="artifacts" class="flex flex-col">
        <template #label>
          <PackageOpen class="size-3.5 shrink-0" aria-hidden="true" />
          {{ t('plugins.management.installed') }}
        </template>
        <PluginCatalogPanel
          v-if="activeTab === 'artifacts'"
          v-model:search="management.catalog.search.value"
          v-model:status="management.catalog.status.value"
          class="min-h-0 flex-1"
          :plugins="management.catalog.items.value"
          :loading-plugin-id="management.loadingPluginId.value"
          :pagination="management.catalog.pagination.value"
          :loading="management.loading.value"
          @change-page="management.catalog.changePage"
          @change-size="management.catalog.changeSize"
          @manage="management.openDetail"
        />
      </ZTabPane>
      <ZTabPane name="extensions" class="flex flex-col">
        <template #label>
          <PanelsTopLeft class="size-3.5 shrink-0" aria-hidden="true" />
          {{ t('plugins.management.extensions') }}
        </template>
        <PluginExtensionsPanel
          v-if="activeTab === 'extensions'"
          class="min-h-0 flex-1"
          :views="management.extensions.value"
          :loading="management.loading.value"
        />
      </ZTabPane>
    </ZTabs>

    <PluginDetailModal
      v-model:section="management.detailSection.value"
      :model-value="management.showDetail.value && !management.updateCheck.open.value"
      :plugin="management.selectedPlugin.value"
      :views="management.extensions.value"
      :loading-history="management.loadingHistory.value"
      :saving="management.savingInstance.value || management.uninstall.busy.value || Boolean(management.busyInstanceId.value || management.busyDigest.value)"
      @update:model-value="management.showDetail.value = $event"
      @accept="management.openAcceptance"
      @create="management.openCreateInstance"
      @edit="management.openEditInstance"
      @enable="management.requestInstanceEnable"
      @disable="management.requestInstanceDisable"
      @delete-configuration="management.requestInstanceDelete"
      @delete-version="management.requestArtifactDelete"
      @rollback="management.openRollback"
      @install-version="management.withHistory(management.openVersionInstall)"
      @select-version-instance="management.selectVersionInstance"
      @check-update="management.withHistory(management.updateCheck.check)"
      @switch-version="management.requestVersionSwitch"
      @uninstall="management.withHistory(management.uninstall.request)"
    />

    <PluginInstallModal
      v-model="management.showInstall.value"
      :mode="management.installMode.value"
      :installed-artifacts="management.artifacts.value"
      :acceptance-artifact="management.acceptanceArtifact.value"
      :credentials="management.credentials.value"
      :saving-credential="management.savingCredential.value"
      :save-credential="management.saveCredential"
      :release="management.release.value"
      :update-source="management.updateSource.value"
      :update-selection="management.updateSelection.value"
      :save-source="management.saveInstallSource"
      :saving="management.installing.value"
      :querying="management.queryingRelease.value"
      :verifying="management.verifyingArtifact.value"
      :verified="management.verifiedArtifact.value"
      @install="management.installArtifact"
      @accept="management.acceptArtifact"
      @query="management.queryRelease"
      @verify="management.verifyArtifact"
      @reset-verification="management.resetArtifactVerification"
      @reset-query="management.resetReleaseQuery"
      @change-mode="management.changeInstallMode"
      @delete-credential="management.requestCredentialDelete"
    />

    <PluginUpdateCheckModal
      v-model="management.updateCheck.open.value"
      :plugin="management.updateCheck.plugin.value"
      :result="management.updateCheck.result.value"
      :checking="management.updateCheck.checking.value"
      :upgrading="management.installing.value"
      @install="management.updateCheck.open.value = false; management.openCheckedUpdate($event)"
      @upgrade="management.upgradeCheckedPlugin"
    />

    <PluginConfigurationModal
      v-model="management.showInstance.value"
      :instance="management.editingInstance.value"
      :artifact="management.configurationArtifact.value"
      :draft="management.configurationDraft.value"
      :error="management.configurationError.value"
      :saving="management.savingInstance.value"
      @save="management.saveInstance"
    />

    <ZConfirmDialog
      v-model="management.showVersionSwitch.value"
      :title="t('plugins.management.switchPluginVersion')"
      :description="t('plugins.management.switchHelp')"
      :confirm-text="t('plugins.enable.confirmSwitch')"
      :loading="Boolean(management.busyInstanceId.value)"
      @confirm="management.confirmVersionSwitch"
    >
      <p v-if="management.pendingVersionSwitch.value" class="m-0 wrap-anywhere text-z-sm">
        {{ pluginInstanceLabel(management.pendingVersionSwitch.value.instance, management.instances.value) }}：
        {{ management.pendingVersionSwitch.value.currentVersion }} → {{ management.pendingVersionSwitch.value.artifact.metadata.version }}
      </p>
    </ZConfirmDialog>

    <PluginRollbackModal
      v-model="management.showRollback.value"
      :instance="management.rollbackInstance.value"
      :plan="management.rollbackPlan.value"
      :loading="management.loadingRollback.value"
      :saving="Boolean(management.busyInstanceId.value)"
      @confirm="management.confirmRollback"
      @reload="management.openRollback"
    />

    <PluginEnableModal
      v-model="management.showEnableConfirmation.value"
      :request="management.pendingEnable.value?.request"
      :compatibility-warning="management.pendingEnable.value?.compatibilityWarning"
      :metadata="management.pendingEnable.value?.artifact.metadata"
      :replacements="management.pendingEnable.value?.replacements ?? []"
      :saving="management.savingInstance.value"
      @confirm="management.confirmInstanceEnable"
      @closed="management.pendingEnable.value = null"
    />

    <ZConfirmDialog
      v-model="management.showArtifactDelete.value"
      :title="t('plugins.management.deletePluginVersion')"
      :description="t('plugins.management.deleteVersionHelp')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="Boolean(management.busyDigest.value)"
      @confirm="management.confirmArtifactDelete"
    >
      <div class="flex min-w-0 items-center gap-2 text-z-sm font-normal">
        <p class="m-0 min-w-0 wrap-anywhere">
          {{ t('plugins.management.delete', { displayName: management.pendingArtifact.value?.metadata.displayName, version: management.pendingArtifact.value?.metadata.version }) }}
        </p>
        <PluginHelpPopover :label="t('plugins.management.versionDeletionDetails')">
          <p>
            {{ t('plugins.management.deleteVersionInUse') }}
          </p>
          <p>
            {{ t('plugins.management.deleteVersionCleanupHelp') }}
          </p>
          <p>
            SHA-256
          </p>
          <p class="break-all font-mono">
            {{ management.pendingArtifact.value?.metadata.sha256 }}
          </p>
        </PluginHelpPopover>
      </div>
      <p class="mt-3 mb-0 text-z-xs font-normal text-z-text-secondary">
        {{ t('plugins.management.deleteVersionCleanupLabel') }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="management.showInstanceDelete.value"
      :title="t('plugins.management.deletePluginConfiguration')"
      :description="t('plugins.management.deleteConfigurationWarning')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="Boolean(management.busyInstanceId.value)"
      :confirm-disabled="providerRemovalBlocked(management.pendingDeleteInstance.value)"
      @confirm="management.confirmInstanceDelete"
    >
      <div class="grid gap-3 text-z-sm font-normal">
        <p v-if="management.pendingDeleteInstance.value" class="m-0 wrap-anywhere">
          {{ pluginInstanceLabel(management.pendingDeleteInstance.value, management.instances.value) }}
        </p>
        <PluginRemovalImpact v-if="management.pendingDeleteInstance.value" :instance="management.pendingDeleteInstance.value" />
        <p v-if="providerRemovalBlocked(management.pendingDeleteInstance.value)" role="alert" class="m-0 wrap-anywhere text-z-xs text-z-warning-text">
          {{ t('plugins.uninstall.waitForDrain', { name: management.pendingDeleteInstance.value?.name }) }}
        </p>
        <p class="m-0 text-z-xs">
          {{ t('plugins.management.deleteConfigurationHelp') }}
        </p>
      </div>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="management.uninstall.open.value"
      :title="t('plugins.details.uninstallPlugin')"
      :description="t('plugins.management.uninstallWarning')"
      destructive
      :confirm-text="t('plugins.management.confirmUninstall')"
      :loading="management.uninstall.busy.value"
      :confirm-disabled="Boolean(management.uninstall.blockedInstance.value) || !management.uninstall.acknowledged.value"
      @confirm="management.uninstall.confirm"
    >
      <div class="grid gap-3 text-z-sm font-normal">
        <p class="m-0 wrap-anywhere">
          {{ t('plugins.management.versionCount', { displayName: management.uninstall.pending.value?.artifact.metadata.displayName, count: management.uninstall.pending.value?.artifacts.length }) }}
        </p>
        <ul v-if="management.uninstall.pending.value?.configurations.length" class="m-0 max-h-40 space-y-1 overflow-y-auto pl-4">
          <li v-for="instance in management.uninstall.pending.value.configurations" :key="instance.id" class="wrap-anywhere">
            {{ pluginInstanceLabel(instance, management.uninstall.pending.value.configurations) }}
            <PluginRemovalImpact :instance="instance" />
          </li>
        </ul>
        <div class="flex items-center gap-1.5 text-z-xs text-z-text-secondary">
          <span>{{ t('plugins.management.uninstallCleanupLabel') }}</span>
          <PluginHelpPopover :label="t('plugins.management.uninstallCleanupInstructions')">
            <p>
              {{ t('plugins.management.uninstallCleanupHelp') }}
            </p>
            <p>
              {{ t('plugins.management.disableInsteadHelp') }}
            </p>
          </PluginHelpPopover>
        </div>
        <p v-if="management.uninstall.blockedInstance.value" role="alert" class="m-0 wrap-anywhere text-z-xs text-z-warning-text">
          {{ t('plugins.uninstall.waitForDrain', { name: pluginInstanceLabel(management.uninstall.blockedInstance.value, management.instances.value) }) }}
        </p>
        <ZCheckbox v-else v-model="management.uninstall.acknowledged.value" :label="t('plugins.management.permanentDeleteLabel')" :disabled="management.uninstall.busy.value" />
        <p v-if="management.uninstall.progress.value" role="status" class="m-0 text-z-xs text-z-text-secondary">
          {{ management.uninstall.progress.value }}
        </p>
      </div>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="management.showCredentialDelete.value"
      :title="t('plugins.management.deleteDownloadCredentials')"
      :description="t('plugins.management.itCannotBeDeletedWhileItIs')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="Boolean(management.busyCredentialId.value)"
      @confirm="management.confirmCredentialDelete"
    >
      <p class="m-0 wrap-anywhere text-z-sm font-normal">
        {{ management.pendingCredential.value?.name }}
      </p>
    </ZConfirmDialog>
  </div>
</template>
