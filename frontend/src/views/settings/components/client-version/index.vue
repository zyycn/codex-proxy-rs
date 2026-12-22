<script setup lang="ts">
import { ZCard, ZFormItem, ZIconButton, ZInput, ZSwitch } from '@codex-proxy/ui'
import { CircleHelp, MonitorUp, TerminalSquare } from '@lucide/vue'
import { computed, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import ClientVersionGuideModal from './ClientVersionGuideModal.vue'

defineOptions({ name: 'ClientVersionSettings' })

defineProps<{ disabled: boolean }>()

const showGuide = shallowRef(false)

const { t, locale } = useI18n({ useScope: 'global' })

const clientHelp = computed(() => [
  t('settings.clientVersion.officialHelp'),
  t('settings.clientVersion.allHelp'),
  t('settings.clientVersion.identificationHelp'),
])

const requireCodexClient = defineModel<boolean>('requireCodexClient', { required: true })
const minCodexDesktopVersion = defineModel<string>('minCodexDesktopVersion', { required: true })
const minCodexCliVersion = defineModel<string>('minCodexCliVersion', { required: true })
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

    <template #actions>
      <div class="flex items-center justify-end gap-1">
        <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.clientVersion.requireCodexClient') })">
          <div class="space-y-2">
            <p v-for="paragraph in clientHelp" :key="paragraph">
              {{ paragraph }}
            </p>
          </div>
        </HelpPopover>
        <ZSwitch
          v-model="requireCodexClient"
          :aria-label="t('settings.clientVersion.requireCodexClient')"
          :aria-description="clientHelp.join('\n')"
          :active-text="t('settings.clientVersion.official')"
          :inactive-text="t('common.values.all')"
          inline-prompt
          :width="locale === 'en' ? 68 : 56"
          :disabled="disabled"
        />
      </div>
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
          :disabled="disabled"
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
          :disabled="disabled"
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
