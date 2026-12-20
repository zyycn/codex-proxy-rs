<script setup lang="ts">
import type { ThemeEditorDraft } from '@codex-proxy/ui/theme-editor'
import { ZButton } from '@codex-proxy/ui'
import { normalizeThemeCustomization } from '@codex-proxy/ui/theme'
import { ZThemeEditor } from '@codex-proxy/ui/theme-editor'
import { Check, Save } from '@lucide/vue'
import { computed, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { useThemeStore } from '@/stores/modules/theme'
import ThemeEditorPreview from './ThemeEditorPreview.vue'

const { t } = useI18n({ useScope: 'global' })
const themeStore = useThemeStore()
const saved = computed<ThemeEditorDraft>(() => ({
  preset: themeStore.themePreset,
  mode: themeStore.themeMode,
  color: themeStore.themeColor,
  customColor: themeStore.customThemeColor,
  customization: normalizeThemeCustomization(themeStore.themeCustomization),
}))
const draft = shallowRef(saved.value)
const stylesRevision = shallowRef(0)

function saveTheme(event: MouseEvent) {
  if (!themeStore.setThemeConfiguration(draft.value, event)) {
    ZNotification.error({
      message: t('appearance.settings.invalidTheme'),
    })
    return
  }
  draft.value = saved.value
  ZNotification.success({
    position: 'bottom-right',
    message: t('appearance.settings.themeSavedAndApplied'),
  })
}
</script>

<template>
  <ZThemeEditor
    v-model="draft"
    :baseline="saved"
    :title="t('navigation.appearance')"
    :description="t('appearance.settings.description')"
    :styles-revision="stylesRevision"
  >
    <template #status="{ dirty, count }">
      {{ dirty ? t('appearance.settings.pendingChanges', { count }) : t('appearance.settings.synced') }}
    </template>
    <template #actions="{ dirty }">
      <ZButton size="small" type="primary" :disabled="!dirty" @click="saveTheme">
        <template #icon>
          <Save v-if="dirty" class="size-3.5" />
          <Check v-else class="size-3.5" />
        </template>
        {{ dirty ? t('appearance.settings.saveAndApply') : t('appearance.settings.saved') }}
      </ZButton>
    </template>
    <template #preview="{ scene, variables }">
      <ThemeEditorPreview
        :scene="scene"
        :variables="variables"
        :festival="themeStore.activeFestival"
        @loaded="stylesRevision++"
      />
    </template>
  </ZThemeEditor>
</template>
