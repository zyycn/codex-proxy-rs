<script setup lang="ts">
import type { Account, AccountGroupRef, AccountModelAccess } from '@/api'
import { ZButton, ZDialog, ZForm, ZFormItem, ZSegmented } from '@codex-proxy/ui'
import { computed, ref, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { batchUpdateAccounts } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { notification as ZNotification } from '@/plugins/notification'
import { useAccountSettingsFormRules } from '../composables/useAccountSettingsFormRules'
import { accountSchedulingValues, concurrencyLimitInput } from '../utils/schedulingForm'
import AccountSettingsFields from './AccountSettingsFields.vue'

const props = defineProps<{
  accounts: Account[]
  groups: AccountGroupRef[]
  groupsLoading: boolean
}>()

const emit = defineEmits<{
  catalogRefreshed: []
  saved: []
  failed: []
  closed: []
}>()

const { t } = useI18n({ useScope: 'global' })
const open = shallowRef(true)
const { loading: saving, run } = useAsyncAction()
const catalogAccount = props.accounts[0]
const provider = props.accounts.every(account => account.provider === catalogAccount?.provider)
  ? catalogAccount?.provider
  : undefined
const enabled = shallowRef<boolean>()
const concurrencyLimit = shallowRef(sharedConcurrencyLimit(props.accounts))
const perKeyConcurrencyLimit = shallowRef(sharedPerKeyConcurrencyLimit(props.accounts))
const weight = shallowRef(sharedWeight(props.accounts))
const modelAccess = ref<AccountModelAccess>()
const proxyMode = shallowRef('preserve')
const proxyId = shallowRef('')
const selectedGroupIds = ref(sharedGroupIds(props.accounts))
// 初始共同值只用于展示，批量保存仅覆盖用户改过的字段
const editedFields = new Set<'concurrencyLimit' | 'perKeyConcurrencyLimit' | 'weight' | 'groupIds'>()
watch(concurrencyLimit, () => editedFields.add('concurrencyLimit'), { flush: 'sync' })
watch(perKeyConcurrencyLimit, () => editedFields.add('perKeyConcurrencyLimit'), { flush: 'sync' })
watch(weight, () => editedFields.add('weight'), { flush: 'sync' })
watch(selectedGroupIds, () => editedFields.add('groupIds'), { flush: 'sync' })

const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = computed(() => ({
  concurrencyLimit: concurrencyLimit.value,
  perKeyConcurrencyLimit: perKeyConcurrencyLimit.value,
  weight: weight.value,
  modelAccess: modelAccess.value,
  proxyMode: proxyMode.value,
  proxyId: proxyId.value,
}))
const rules = useAccountSettingsFormRules(() => form.value, { editedFields })

async function requestSave() {
  if (saving.value || !props.accounts.length || props.groupsLoading || !await formRef.value?.validate().catch(() => false))
    return
  if (enabled.value === undefined && modelAccess.value === undefined
    && editedFields.size === 0 && proxyMode.value === 'preserve') {
    open.value = false
    return
  }
  const scheduling = accountSchedulingValues(
    concurrencyLimit.value,
    perKeyConcurrencyLimit.value,
    weight.value,
  )

  await run(async () => {
    const accountIds = props.accounts.map(account => account.id)
    await batchUpdateAccounts({
      accountIds,
      modelAccess: modelAccess.value,
      outboundProxyId: proxyMode.value === 'preserve'
        ? undefined
        : proxyMode.value === 'deployment'
          ? ''
          : proxyId.value.trim(),
      enabled: enabled.value,
      concurrencyLimit: editedFields.has('concurrencyLimit')
        ? scheduling.concurrencyLimit
        : undefined,
      perKeyConcurrencyLimit: editedFields.has('perKeyConcurrencyLimit')
        ? scheduling.perKeyConcurrencyLimit
        : undefined,
      weight: editedFields.has('weight')
        ? scheduling.weight
        : undefined,
      groupIds: editedFields.has('groupIds')
        ? [
            ...new Set(selectedGroupIds.value),
          ]
        : undefined,
    })
    open.value = false
    ZNotification.success({
      message: t('accounts.batchEdit.saved', { count: accountIds.length }),
    })
    emit('saved')
  }, {
    onError: () => emit('failed'),
  })
}

const schedulingModes = computed(() => [
  {
    value: 'preserve',
    label: t('accounts.scheduling.preserve'),
  },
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
  get: () => enabled.value === undefined
    ? 'preserve'
    : enabled.value ? 'enabled' : 'disabled',
  set: (value: string) => {
    enabled.value = value === 'preserve'
      ? undefined
      : value === 'enabled'
  },
})

function sharedConcurrencyLimit(accounts: Account[]) {
  const first = accounts[0]?.concurrencyLimit ?? null
  return accounts.every(account => account.concurrencyLimit === first)
    ? concurrencyLimitInput(first)
    : ''
}

function sharedPerKeyConcurrencyLimit(accounts: Account[]) {
  const first = accounts[0]?.perKeyConcurrencyLimit ?? null
  return accounts.every(account => account.perKeyConcurrencyLimit === first)
    ? concurrencyLimitInput(first)
    : ''
}

function sharedWeight(accounts: Account[]) {
  const first = accounts[0]?.weight ?? 1
  return accounts.every(account => account.weight === first)
    ? String(first)
    : '1'
}

function sharedGroupIds(accounts: Account[]) {
  const [first, ...rest] = accounts
  if (!first)
    return []

  const shared = new Set(first.groups.map(group => group.id))
  for (const account of rest) {
    const current = new Set(account.groups.map(group => group.id))
    for (const groupId of shared) {
      if (!current.has(groupId))
        shared.delete(groupId)
    }
  }
  return [...shared]
}
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="t('accounts.batchEdit.title')"
    :description="t('accounts.batchEdit.selectionTitle', { count: accounts.length })"
    width="48rem"
    :show-close="!saving" :close-on-click-modal="!saving" :close-on-press-escape="!saving"
    @closed="emit('closed')"
  >
    <ZForm ref="formElement" :model="form" :rules="rules" :validate-on-rule-change="false" scroll-to-error focus-on-error novalidate @submit="requestSave">
      <AccountSettingsFields
        v-model:concurrency-limit="concurrencyLimit"
        v-model:per-key-concurrency-limit="perKeyConcurrencyLimit"
        v-model:weight="weight"
        v-model:model-access="modelAccess"
        v-model:selected-group-ids="selectedGroupIds"
        v-model:proxy-mode="proxyMode"
        v-model:proxy-id="proxyId"
        preserve-model-access
        :model-account="catalogAccount"
        :provider="provider"
        :groups="groups"
        :groups-loading="groupsLoading"
        :disabled="saving"
        @catalog-refreshed="emit('catalogRefreshed')"
      >
        <template #scheduling>
          <ZFormItem :label="t('accounts.scheduling.scheduling')">
            <ZSegmented
              v-model="schedulingMode"
              class="w-80 min-w-0 max-w-full"
              :aria-label="t('accounts.scheduling.scheduling')"
              :options="schedulingModes"
              :disabled="saving"
            />
          </ZFormItem>
        </template>
      </AccountSettingsFields>
    </ZForm>

    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton
        type="primary"
        :loading="saving"
        :disabled="accounts.length === 0 || groupsLoading"
        @click="requestSave"
      >
        {{ t('common.actions.save') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
