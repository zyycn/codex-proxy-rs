<script setup lang="ts">
import type { CodexDesktopWindowsDownloads } from '@/api'
import { ZButton, ZDialog, ZSegmented } from '@codex-proxy/ui'
import { MonitorUp, PackageOpen, TerminalSquare } from '@lucide/vue'
import { shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { getCodexDesktopWindowsDownloads } from '@/api'
import ClientCliInstallPanel from './ClientCliInstallPanel.vue'
import ClientDesktopInstallPanel from './ClientDesktopInstallPanel.vue'

defineOptions({ name: 'ClientVersionGuideModal' })

const { t } = useI18n({ useScope: 'global' })

type ClientSection = 'desktop' | 'cli'

const open = defineModel<boolean>({ default: false })
const loading = shallowRef(false)
const downloads = shallowRef<CodexDesktopWindowsDownloads | null>(null)

async function load(refresh = false): Promise<void> {
  if (loading.value)
    return
  loading.value = true
  try {
    downloads.value = await getCodexDesktopWindowsDownloads({ refresh })
  }
  catch {
    // 请求层统一提示失败，保留上次可用的下载链接
  }
  finally {
    loading.value = false
  }
}

watch(open, (visible) => {
  if (visible && !downloads.value)
    void load()
})

const activeSection = shallowRef<ClientSection>('desktop')
const sectionOptions = [
  { label: 'Codex Desktop', value: 'desktop', icon: MonitorUp },
  { label: 'Codex CLI', value: 'cli', icon: TerminalSquare },
]
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('settings.clientVersion.codexClientUpgrade')"
    :description="t('settings.clientVersion.guideDescription')"
    type="info"
    width="48rem"
  >
    <template #icon>
      <PackageOpen class="size-4.5 text-z-info" />
    </template>

    <div class="grid gap-4">
      <ZSegmented
        v-model="activeSection"
        :aria-label="t('settings.clientProfile.clientType')"
        :options="sectionOptions"
        size="large"
        class="w-full"
      />

      <ClientDesktopInstallPanel
        v-if="activeSection === 'desktop'"
        :downloads="downloads"
        :loading="loading"
        @refresh="load(true)"
      />
      <ClientCliInstallPanel v-else />
    </div>

    <template #footer>
      <ZButton type="primary" @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
