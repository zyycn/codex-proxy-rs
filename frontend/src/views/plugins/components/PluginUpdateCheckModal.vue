<script setup lang="ts">
import type { PluginUpdateSelection } from '../composables/usePluginUpdateCheck'

import type { InstalledPlugin } from '../utils/catalog'
import { ZButton, ZDialog, ZTag } from '@codex-proxy/ui'
import { ArrowRight, Download, LoaderCircle } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { dialogBusyProps } from '@/utils/dialog'
import { pluginInstanceLabel } from '../utils/catalog'
import { isNewerPluginVersion } from '../utils/updates'
import PluginHelpPopover from './PluginHelpPopover.vue'

const props = defineProps<{ plugin: InstalledPlugin | null, result: PluginUpdateSelection | null, checking: boolean, upgrading: boolean }>()

defineEmits<{ install: [selection: PluginUpdateSelection], upgrade: [selection: PluginUpdateSelection] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const current = computed(() => props.plugin?.artifact.metadata)
const description = computed(() => props.plugin && props.result?.instance && props.plugin.configurations.length > 1
  ? pluginInstanceLabel(props.result.instance, props.plugin.configurations)
  : current.value?.displayName)
const candidate = computed(() => props.result?.artifact?.metadata)
const newer = computed(() => Boolean(current.value && candidate.value && isNewerPluginVersion(current.value, candidate.value)))
const canInstall = computed(() => props.result?.artifact || props.result?.release?.assets.some(asset => /\.(?:tar\.gz|tgz)$/i.test(asset.name)))
const status = computed(() => {
  if (!candidate.value)
    return t('plugins.updates.packageRequired')
  if (current.value?.sha256 === candidate.value.sha256)
    return t('plugins.updates.currentlyUsingThisVersion')
  if (newer.value)
    return t('plugins.updates.verifiedUpdate')
  return current.value?.version === candidate.value.version
    ? t('plugins.updates.sameVersionDifferentContent')
    : t('plugins.updates.noHigherVersionFound')
})
</script>

<template>
  <ZDialog v-model="open" :title="t('plugins.updates.pluginUpdate')" :description="description" width="36rem" v-bind="dialogBusyProps(upgrading)">
    <div v-if="checking" role="status" class="flex items-center gap-2 py-4 text-z-sm text-z-text-secondary">
      <LoaderCircle class="size-4 animate-spin motion-reduce:animate-none" />
      {{ t('plugins.updates.checkingDescription') }}
    </div>
    <div v-else-if="result" class="grid gap-4 text-z-sm">
      <div class="grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-center gap-4 rounded-z bg-z-fill-alter p-4" :aria-label="t('plugins.updates.versionComparison')">
        <div class="grid min-w-0 gap-2">
          <span class="text-z-xs text-z-text-secondary">{{ t('plugins.catalog.currentVersion') }}</span>
          <strong class="break-all font-mono text-z font-emphasis">{{ current?.version }}</strong>
        </div>
        <ArrowRight class="size-4 text-z-text-quaternary" aria-hidden="true" />
        <div class="grid min-w-0 gap-2">
          <div class="flex flex-wrap items-center gap-2 text-z-xs text-z-text-secondary">
            <span>{{ candidate ? t('plugins.rollback.targetVersion') : t('plugins.updates.postTag') }}</span>
            <ZTag v-if="result.release?.prerelease" type="warning" size="small">
              {{ t('plugins.installation.preRelease') }}
            </ZTag>
          </div>
          <strong class="break-all font-mono text-z font-emphasis" :class="newer ? 'text-z-primary-text' : 'text-z-text'">{{ candidate?.version ?? result.release?.tag }}</strong>
        </div>
      </div>
      <div class="flex items-center gap-1.5 text-z-xs text-z-text-secondary">
        <span role="status">{{ status }}</span>
        <PluginHelpPopover :label="t('plugins.updates.updateInspectionInstructions')">
          {{ t('plugins.updates.configurationHelp') }}
        </PluginHelpPopover>
      </div>
      <p v-if="newer" class="m-0 text-z-xs leading-relaxed text-z-text-secondary">
        {{ t('plugins.updates.trustNotice') }}
      </p>
      <span v-if="!canInstall" class="text-z-xs text-z-text-secondary">{{ t('plugins.updates.thereIsNoTarGzOrTgzPlugin') }}</span>
    </div>
    <template #footer>
      <ZButton :disabled="upgrading" @click="open = false">
        {{ checking ? t('common.actions.cancel') : t('common.actions.close') }}
      </ZButton>
      <ZButton v-if="result?.instance && result.request && newer" type="primary" :loading="upgrading" :disabled="upgrading" @click="$emit('upgrade', result)">
        <template #icon>
          <Download class="size-4" />
        </template>
        {{ t('plugins.updates.upgradeTo', { version: candidate?.version }) }}
      </ZButton>
      <ZButton v-else-if="result && canInstall && (!candidate || (newer && !result.instance))" type="primary" :disabled="upgrading" @click="$emit('install', result)">
        {{ candidate ? t('plugins.updates.continueInstallation') : t('plugins.assets.selectPluginPackage') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
