<script setup lang="ts">
import type { AccountCreateForm } from './accountCreate'
import type { AccountGroupRef } from '@/api'
import { LayoutGrid } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import ProviderSelect from '@/components/ProviderSelect.vue'
import { isBuiltinProvider } from '@/providers/catalog'
import AccountSettingsFields from '../AccountSettingsFields.vue'
import { accountCreateProvider } from './accountCreate'

defineProps<{
  groups: AccountGroupRef[]
  groupsLoading: boolean
  disabled: boolean
}>()

const { t } = useI18n({ useScope: 'global' })

const form = defineModel<AccountCreateForm>({ required: true })
const source = computed({
  get: () => form.value.source?.kind === 'provider'
    ? form.value.source.id
    : form.value.source?.kind ?? '',
  set: (value: string) => {
    if (value !== 'bundle' && !isBuiltinProvider(value))
      return
    form.value.source = value === 'bundle'
      ? { kind: 'bundle' }
      : {
          kind: 'provider',
          id: value,
        }
  },
})

const name = computed({
  get: () => form.value.source?.kind === 'provider'
    ? form.value.name
    : undefined,
  set: (value: string | undefined) => {
    if (value !== undefined)
      form.value.name = value
  },
})
</script>

<template>
  <div class="@container/setup grid gap-6">
    <fieldset class="m-0 min-w-0 border-0 p-0">
      <legend class="mb-3 p-0 text-z font-medium text-z-text-secondary">
        {{ t('accounts.onboarding.accountPlatform') }}
      </legend>
      <ProviderSelect
        v-model="source"
        class="w-full @max-md/setup:[&>button]:px-1 @max-xs/setup:[&_svg]:hidden"
        :aria-label="t('accounts.onboarding.selectAccountPlatform')"
        :leading-option="{ value: 'bundle', label: t('accounts.onboarding.batchImport'), icon: LayoutGrid }"
        display="label"
        :disabled="disabled"
        size="large"
      />
    </fieldset>
    <AccountSettingsFields
      v-model:name="name"
      v-model:notes="form.notes"
      v-model:platform-icon="form.platformIcon"
      v-model:enabled="form.enabled"
      v-model:concurrency-limit="form.concurrencyLimit"
      v-model:rpm-limit="form.rpmLimit"
      v-model:weight="form.weight"
      v-model:model-access="form.modelAccess"
      v-model:selected-group-ids="form.groupIds"
      v-model:proxy-mode="form.proxyMode"
      v-model:proxy-id="form.proxyId"
      preserve-model-access
      show-platform-icon

      :groups="groups"
      :provider="accountCreateProvider(form)"
      :groups-loading="groupsLoading"
      :preserve-proxy="false"
      :disabled="disabled"
      :name-placeholder="t('accounts.onboarding.namePlaceholder')"
      :notes-placeholder="t('accounts.onboarding.notesPlaceholder')"
    />
  </div>
</template>
