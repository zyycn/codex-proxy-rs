<script setup lang="ts">
import type { Account, AccountGroupRef, AccountModelAccess } from '@/api'

import { ZFormItem, ZInput, ZSegmented, ZTextarea } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountModelAccessField from '@/components/account-model-access-field/index.vue'
import AccountGroupCheckboxGrid from '@/components/AccountGroupCheckboxGrid.vue'
import PlatformIconField from '@/components/PlatformIconField.vue'
import { providerAccounts } from '@/providers/accounts'
import AccountProxyField from './account-proxy-field/index.vue'

withDefaults(defineProps<{
  groups: AccountGroupRef[]
  groupsLoading: boolean
  disabled: boolean
  currentProxyId?: string | null
  endpoint?: string | null
  accountId?: string
  provider?: string
  modelAccount?: Pick<Account, 'id' | 'provider'>
  preserveProxy?: boolean
  preserveModelAccess?: boolean
  showScheduling?: boolean
  connectionSharesSchedulingRow?: boolean
  showPlatformIcon?: boolean
  namePlaceholder?: string
  notesPlaceholder?: string
}>(), { preserveProxy: true, showScheduling: true })

const emit = defineEmits<{ catalogRefreshed: [] }>()
const { t } = useI18n({ useScope: 'global' })

const name = defineModel<string>('name')
const notes = defineModel<string>('notes')
const platformIcon = defineModel<string>('platformIcon')
const modelAccess = defineModel<AccountModelAccess | undefined>('modelAccess', { required: true })
const enabled = defineModel<boolean>('enabled')
const concurrencyLimit = defineModel<string>('concurrencyLimit', { required: true })
const perKeyConcurrencyLimit = defineModel<string>('perKeyConcurrencyLimit', { required: true })
const weight = defineModel<string>('weight', { required: true })
const proxyMode = defineModel<string>('proxyMode', { required: true })
const proxyId = defineModel<string>('proxyId', { required: true })
const selectedGroupIds = defineModel<string[]>('selectedGroupIds', { required: true })
const schedulingOptions = computed(() => [
  {
    value: 'enabled',
    label: t('accounts.actions.enableScheduling'),
  },
  {
    value: 'disabled',
    label: t('accounts.actions.disableScheduling'),
  },
])
const schedulingMode = computed({
  get: () => enabled.value ? 'enabled' : 'disabled',
  set: (value: string) => { enabled.value = value === 'enabled' },
})
</script>

<template>
  <div class="grid gap-4.5 sm:grid-cols-2">
    <div v-if="name !== undefined || showPlatformIcon" class="grid gap-x-4 sm:col-span-2 sm:grid-cols-2">
      <ZFormItem v-if="name !== undefined" prop="name" :label="t('accounts.credentials.accountName')">
        <ZInput
          v-model="name"
          :aria-label="t('accounts.credentials.accountName')"
          :placeholder="namePlaceholder ?? t('accounts.editor.namePlaceholder')"
          :disabled="disabled"
        />
      </ZFormItem>
      <PlatformIconField v-if="showPlatformIcon" v-model="platformIcon" :provider="provider" :disabled="disabled" />
    </div>
    <!-- 凭据字段占整行，只有带末组连接选项的编辑器与并发、权重共用一行 -->
    <slot name="connection" />

    <div class="grid gap-4.5" :class="[connectionSharesSchedulingRow ? 'sm:col-span-2 md:col-span-1' : 'sm:col-span-2', (showScheduling || $slots.scheduling) ? 'sm:grid-cols-2' : 'sm:grid-cols-3']">
      <slot name="scheduling">
        <ZFormItem v-if="showScheduling" :label="t('accounts.scheduling.scheduling')">
          <ZSegmented v-model="schedulingMode" class="w-full" :aria-label="t('accounts.scheduling.switchAccountSchedule')" :options="schedulingOptions" :disabled="disabled" />
        </ZFormItem>
      </slot>
      <ZFormItem prop="concurrencyLimit" :label="t('accounts.scheduling.concurrencyLimit')">
        <ZInput
          v-model="concurrencyLimit"
          :aria-label="t('accounts.scheduling.accountConcurrencyLimit')"
          type="number"
          min="1"
          max="4294967295"
          :placeholder="t('accounts.scheduling.defaultHint')"
          :disabled="disabled"
        />
      </ZFormItem>
      <ZFormItem prop="perKeyConcurrencyLimit" :label="t('accounts.scheduling.perKeyConcurrencyLimit')">
        <ZInput
          v-model="perKeyConcurrencyLimit"
          :aria-label="t('accounts.scheduling.accountPerKeyConcurrencyLimit')"
          type="number"
          min="1"
          max="4294967295"
          :placeholder="t('accounts.scheduling.perKeyDefaultHint')"
          :disabled="disabled"
        />
      </ZFormItem>
      <ZFormItem prop="weight" :show-message="Boolean(weight.trim())" :label="t('accounts.scheduling.weight')">
        <ZInput
          v-model="weight"
          :aria-label="t('accounts.scheduling.accountSchedulingWeight')"
          type="number"
          min="1"
          max="100"
          :placeholder="t('accounts.scheduling.weightHelp')"
          :disabled="disabled"
        />
      </ZFormItem>
    </div>

    <AccountModelAccessField v-model="modelAccess" class="sm:col-span-2" form-prop="modelAccess" :account-id="modelAccount?.id ?? accountId" :provider="modelAccount?.provider ?? provider" :image-model-presets="providerAccounts(provider)?.imageModelPresets" :disabled="disabled" :allow-preserve="preserveModelAccess" @refreshed="emit('catalogRefreshed')" />

    <ZFormItem class="sm:col-span-2" :label="t('accounts.scheduling.groupLabel')">
      <AccountGroupCheckboxGrid
        v-model="selectedGroupIds"
        :groups="groups"
        :loading="groupsLoading"
        :disabled="disabled"
      />
    </ZFormItem>
    <AccountProxyField v-model:mode="proxyMode" v-model:proxy-id="proxyId" class="sm:col-span-2" form-prop="proxyId" :preserve="preserveProxy" :current-proxy-id="currentProxyId" :endpoint="endpoint" :account-id="accountId" :disabled="disabled" />
    <ZFormItem v-if="notes !== undefined" class="sm:col-span-2" :label="t('common.fields.notes')">
      <ZTextarea v-model="notes" :rows="3" :maxlength="500" :placeholder="notesPlaceholder ?? t('accounts.editor.notesHelp')" :disabled="disabled" />
    </ZFormItem>
  </div>
</template>
