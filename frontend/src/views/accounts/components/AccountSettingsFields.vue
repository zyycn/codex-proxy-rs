<script setup lang="ts">
import type { AccountLimitField } from '../utils/schedulingForm'
import type { Account, AccountGroupRef, AccountModelAccess } from '@/api'
import { ZButton, ZFormItem, ZInput, ZSegmented, ZTextarea } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountModelAccessField from '@/components/account-model-access-field/index.vue'
import AccountGroupCheckboxGrid from '@/components/AccountGroupCheckboxGrid.vue'
import HelpPopover from '@/components/HelpPopover.vue'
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
  mixedLimits?: ReadonlySet<AccountLimitField>
  showScheduling?: boolean
  connectionSharesSchedulingRow?: boolean
  showPlatformIcon?: boolean
  namePlaceholder?: string
  notesPlaceholder?: string
}>(), { preserveProxy: true, showScheduling: true })

const emit = defineEmits<{ catalogRefreshed: [], editLimit: [key: AccountLimitField] }>()
const { t } = useI18n({ useScope: 'global' })

const name = defineModel<string>('name')
const notes = defineModel<string>('notes')
const platformIcon = defineModel<string>('platformIcon')
const modelAccess = defineModel<AccountModelAccess | undefined>('modelAccess', { required: true })
const enabled = defineModel<boolean>('enabled')
const concurrencyLimit = defineModel<string>('concurrencyLimit', { required: true })
const rpmLimit = defineModel<string>('rpmLimit', { required: true })
const weight = defineModel<string>('weight', { required: true })
const proxyMode = defineModel<string>('proxyMode', { required: true })
const proxyId = defineModel<string>('proxyId', { required: true })
const selectedGroupIds = defineModel<string[]>('selectedGroupIds', { required: true })
const limits = computed(() => [
  {
    key: 'concurrencyLimit',
    model: concurrencyLimit,
    label: t('accounts.scheduling.concurrencyLimit'),
    accessible: t('accounts.scheduling.accountConcurrencyLimit'),
    min: 1,
  },
  {
    key: 'rpmLimit',
    model: rpmLimit,
    label: t('common.fields.requestRate'),
    accessible: t('common.fields.requestRate'),
    min: 0,
  },
] as const)

function updateLimit(field: typeof limits.value[number], value: string) {
  field.model.value = value
  emit('editLimit', field.key)
}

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
    <!-- 凭据字段占整行，只有带末组连接选项的编辑器与调度参数共用一行 -->
    <slot name="connection" />

    <div class="grid gap-4.5" :class="[connectionSharesSchedulingRow ? 'sm:col-span-2 md:col-span-1' : 'sm:col-span-2', showScheduling ? 'sm:grid-cols-2 md:grid-cols-4' : 'sm:grid-cols-3']">
      <ZFormItem v-if="showScheduling" :label="t('accounts.scheduling.scheduling')">
        <ZSegmented v-model="schedulingMode" class="w-full" :aria-label="t('accounts.scheduling.switchAccountSchedule')" :options="schedulingOptions" :disabled="disabled" />
      </ZFormItem>
      <ZFormItem v-for="field in limits" :key="field.key" :prop="field.key" :label="field.label">
        <template v-if="field.key === 'rpmLimit'" #label-extra>
          <HelpPopover :label="field.label">
            {{ t('accounts.scheduling.rpmHelp') }}
          </HelpPopover>
        </template>
        <template v-if="mixedLimits?.has(field.key)" #extra>
          <ZButton link size="small" :disabled="disabled" @click="updateLimit(field, '')">
            {{ t('accounts.batchEdit.useDefault') }}
          </ZButton>
        </template>
        <ZInput
          :model-value="field.model.value"
          :aria-label="field.accessible"
          :aria-description="field.key === 'rpmLimit' ? t('common.units.requestsPerMinute') : undefined"
          type="number"
          :min="field.min"
          max="4294967295"
          :placeholder="mixedLimits?.has(field.key) ? t('accounts.batchEdit.mixedHint') : t('common.values.default')"
          :disabled="disabled"
          @update:model-value="updateLimit(field, $event)"
        />
      </ZFormItem>
      <ZFormItem prop="weight" :show-message="Boolean(weight.trim())" :label="t('accounts.scheduling.weight')">
        <template #label-extra>
          <HelpPopover :label="t('accounts.scheduling.weight')" :content="t('accounts.scheduling.weightHelp')" />
        </template>
        <ZInput
          v-model="weight"
          :aria-label="t('accounts.scheduling.accountSchedulingWeight')"
          type="number"
          min="1"
          max="100"
          placeholder="1–100"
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
