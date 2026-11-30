<script setup lang="ts">
import type { Account } from '@/api'
import { ZButton, ZDialog, ZTextarea } from '@codex-proxy/ui'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { exportAccounts } from '@/api'
import { useCopyText } from '@/composables/useCopyText'
import { useRequestState } from '@/composables/useRequestState'

const props = defineProps<{ account: Account | null }>()
const open = defineModel<boolean>({ default: false })
const { t } = useI18n({ useScope: 'global' })
const copy = useCopyText()
const json = shallowRef('')
const request = useRequestState()
const loading = computed(() => request.loading.value)

watch([
  open,
  () => props.account?.id,
], () => {
  request.invalidate()
  json.value = ''
}, { flush: 'sync' })

async function reveal() {
  const account = props.account
  if (!open.value || !account || request.loading.value || json.value)
    return
  const id = request.start()
  try {
    const file = await exportAccounts({
      accountIds: account.id,
      confirm: 'export_sensitive_accounts',
    }, { signal: request.signal })
    if (request.isCurrent(id))
      json.value = JSON.stringify(file, null, 2)
  }
  catch (error) {
    request.fail(id, error)
  }
  finally {
    request.finish(id)
  }
}
</script>

<template>
  <ZDialog v-model="open" :title="t('accounts.actions.viewConfiguration')" :description="account?.name" width="48rem">
    <div class="grid gap-3">
      <p class="text-z-sm text-z-text-secondary">
        {{ t('accounts.configuration.sensitive') }}
      </p>
      <ZTextarea v-if="json" :model-value="json" :aria-label="t('accounts.actions.viewConfiguration')" class="font-mono" :rows="16" readonly spellcheck="false" />
    </div>
    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
      <ZButton v-if="json" type="primary" @click="copy(json)">
        {{ t('common.actions.copy') }}
      </ZButton>
      <ZButton v-else type="primary" :loading="loading" :disabled="!account" @click="reveal">
        {{ t('accounts.configuration.reveal') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
