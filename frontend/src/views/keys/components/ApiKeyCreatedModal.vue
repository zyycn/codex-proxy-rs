<script setup lang="ts">
import type { BuiltinProvider } from '@/providers/catalog'
import { ZButton } from '@codex-proxy/ui'

import { Upload } from '@lucide/vue'
import { shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import ApiKeyResultDialog from '@/components/ApiKeyResultDialog.vue'
import ClientImportModal from '@/components/ClientImportModal.vue'

defineProps<{ createdKey: string }>()

const emit = defineEmits<{
  importClient: [provider: BuiltinProvider]
  closed: []
}>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ default: false })
const showImport = shallowRef(false)
</script>

<template>
  <ApiKeyResultDialog
    v-model="open"
    :created-key="createdKey"
    :title="t('keys.created.apiKeyCreated')"
    :description="t('keys.created.description')"
    :notice="t('keys.created.accessNotice')"
    @close="showImport = false" @closed="emit('closed')"
  >
    <template #actions>
      <ZButton :disabled="!createdKey" @click="showImport = true">
        <template #icon>
          <Upload class="size-4" />
        </template>
        {{ t('keys.configuration.importTo') }}
      </ZButton>
    </template>
  </ApiKeyResultDialog>
  <ClientImportModal v-model="showImport" @select="emit('importClient', $event)" />
</template>
