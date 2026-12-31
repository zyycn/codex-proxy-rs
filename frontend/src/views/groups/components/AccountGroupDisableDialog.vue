<script setup lang="ts">
import type { AccountGroup } from '@/api'
import { ZConfirmDialog } from '@codex-proxy/ui'
import { computed, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useApiKeyCatalog } from '@/composables/useApiKeyCatalog'

const props = defineProps<{
  group: AccountGroup | null
  loading: boolean
}>()
const emit = defineEmits<{ confirm: [] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const { keys, loadKeys, invalidate } = useApiKeyCatalog()
const referencedKeyNames = computed(() => keys.value.map(key => key.name || key.prefix))

watch(() => open.value ? props.group : null, (group) => {
  if (group?.clientKeyCount)
    void loadKeys(group.id)
  else
    invalidate()
}, { immediate: true })
</script>

<template>
  <ZConfirmDialog
    v-model="open"
    :title="t('groups.page.disableAccountGrouping')"
    :description="t('groups.page.disableDescription')"
    :confirm-text="t('groups.page.confirmDisable')"
    :loading="loading"
    @confirm="emit('confirm')"
  >
    <p class="m-0">
      {{ t('groups.page.disable', { name: group?.name }) }}
    </p>
    <p v-if="group?.clientKeyCount && referencedKeyNames.length > 0" class="mt-2 mb-0 text-z-warning-text">
      {{ t('groups.page.affectedApiKeys', { count: referencedKeyNames.length, value: referencedKeyNames.join('、') }) }}
    </p>
    <p v-else-if="group?.clientKeyCount" class="mt-2 mb-0 text-z-warning-text">
      {{ t('groups.page.affectedKeys', { count: group.clientKeyCount }) }}
    </p>
    <p v-if="group?.pluginMemberCount" class="mt-2 mb-0 text-z-warning-text">
      {{ t('groups.page.affectedPluginAccounts', { count: group.pluginMemberCount }) }}
    </p>
  </ZConfirmDialog>
</template>
