<script setup lang="ts">
import { ZCard, ZFormItem, ZIconButton, ZInput, ZSwitch } from '@codex-proxy/ui'
import { CircleHelp, MonitorUp, TerminalSquare } from '@lucide/vue'
import { shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import ClientVersionGuideModal from './ClientVersionGuideModal.vue'

defineOptions({ name: 'ClientVersionSettings' })

withDefaults(
  defineProps<{
    loading?: boolean
  }>(),
  {
    loading: false,
  },
)

const showGuide = shallowRef(false)

const { t } = useI18n({ useScope: 'global' })

const minCodexDesktopVersion = defineModel<string>('minCodexDesktopVersion', { required: true })
const minCodexCliVersion = defineModel<string>('minCodexCliVersion', { required: true })
const requireCodexClient = defineModel<boolean>('requireCodexClient', { required: true })
</script>

<template>
  <ZCard :description="t('settings.clientVersion.restrictionsDescription')" class="@container">
    <template #title>
      <span class="inline-flex items-center gap-1.5">
        <span>{{ t('settings.clientVersion.clientVersionRestrictions') }}</span>
        <ZIconButton
          link
          :aria-label="t('settings.clientVersion.openGuide')"
          class="size-6!"
          @click="showGuide = true"
        >
          <CircleHelp class="size-3.5" aria-hidden="true" />
        </ZIconButton>
      </span>
    </template>

    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-end">
      <ZFormItem
        prop="minCodexDesktopVersion"
        :label="t('settings.clientVersion.codexDesktopMinimumVersion')"
        :description="t('settings.clientVersion.onlyCheckDesktopVersionEG')"
      >
        <ZInput
          v-model="minCodexDesktopVersion"
          :aria-label="t('settings.clientVersion.codexDesktopMinimumVersion')"
          autocomplete="off"
          spellcheck="false"
          :placeholder="t('common.values.unlimited')"
          :disabled="loading"
        >
          <template #prefix>
            <MonitorUp class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>

      <ZFormItem
        prop="minCodexCliVersion"
        :label="t('settings.clientVersion.codexCliMinimumVersion')"
        :description="t('settings.clientVersion.minimumVersionHelp')"
      >
        <ZInput
          v-model="minCodexCliVersion"
          :aria-label="t('settings.clientVersion.codexCliMinimumVersion')"
          autocomplete="off"
          spellcheck="false"
          :placeholder="t('common.values.unlimited')"
          :disabled="loading"
        >
          <template #prefix>
            <TerminalSquare class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>
    </div>

    <div class="mt-4.5 flex min-w-0 items-center justify-between gap-4 border-t border-(--el-border-color-lighter) pt-4.5">
      <div class="min-w-0 space-y-1">
        <div class="text-sm font-medium text-(--el-text-color-primary)">
          {{ t('settings.clientVersion.requireCodexClient') }}
        </div>
        <p class="text-xs text-(--el-text-color-secondary)">
          {{ t('settings.clientVersion.requireCodexClientHelp') }}
        </p>
      </div>
      <ZSwitch
        v-model="requireCodexClient"
        class="shrink-0"
        :aria-label="t('settings.clientVersion.requireCodexClient')"
        :active-text="t('common.values.on')"
        :inactive-text="t('common.values.off')"
        inline-prompt
        :width="56"
        :disabled="loading"
      />
    </div>
  </ZCard>
  <ClientVersionGuideModal v-model="showGuide" />
</template>
