<script setup lang="ts">
import { ZCard, ZFormItem, ZIconButton, ZInput } from '@codex-proxy/ui'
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
</script>

<template>
  <ZCard :description="t('settings.clientVersion.restrictionsDescription')" class="@container">
    <template #title>
      <span class="inline-flex items-center gap-1.5">
        <span>{{ t('settings.clientVersion.clientVersionRestrictions') }}</span>
        <ZIconButton
          variant="link"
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
  </ZCard>
  <ClientVersionGuideModal v-model="showGuide" />
</template>
