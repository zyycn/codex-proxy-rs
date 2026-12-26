<script setup lang="ts">
import type { AccountLimitField } from '../utils/schedulingForm'
import type { Account, AccountGroupRef, AccountModelAccess } from '@/api'
import { ZButton, ZDialog, ZForm } from '@codex-proxy/ui'
import { computed, ref, shallowReactive, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { batchUpdateAccounts, MAX_ACCOUNT_BATCH_UPDATE } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { notification as ZNotification } from '@/plugins/notification'
import { dialogBusyProps } from '@/utils/dialog'
import { useAccountSettingsFormRules } from '../composables/useAccountSettingsFormRules'
import { accountLimitInput, accountSchedulingValues } from '../utils/schedulingForm'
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
const mixedLimits = shallowReactive(new Set<AccountLimitField>())
const concurrencyLimit = shallowRef(initialLimit('concurrencyLimit'))
const rpmLimit = shallowRef(initialLimit('rpmLimit'))
const weight = shallowRef(sharedWeight(props.accounts))
const modelAccess = ref<AccountModelAccess>()
const proxyMode = shallowRef('preserve')
const proxyId = shallowRef('')
const selectedGroupIds = ref(sharedGroupIds(props.accounts))
// 初始共同值只用于展示，批量保存仅覆盖用户改过的字段
const editedFields = new Set<AccountLimitField | 'weight' | 'groupIds'>()
watch(weight, () => editedFields.add('weight'), { flush: 'sync' })
watch(selectedGroupIds, () => editedFields.add('groupIds'), { flush: 'sync' })

const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = computed(() => ({
  concurrencyLimit: concurrencyLimit.value,
  rpmLimit: rpmLimit.value,
  weight: weight.value,
  modelAccess: modelAccess.value,
  proxyMode: proxyMode.value,
  proxyId: proxyId.value,
}))
const rules = useAccountSettingsFormRules(() => form.value, { editedFields })
const saveDisabled = computed(() => !props.accounts.length || props.accounts.length > MAX_ACCOUNT_BATCH_UPDATE || props.groupsLoading)

async function requestSave() {
  if (saving.value || saveDisabled.value || !await formRef.value?.validate().catch(() => false))
    return
  if (modelAccess.value === undefined && editedFields.size === 0 && proxyMode.value === 'preserve') {
    open.value = false
    return
  }
  const scheduling = accountSchedulingValues(form.value)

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
      concurrencyLimit: editedFields.has('concurrencyLimit')
        ? scheduling.concurrencyLimit
        : undefined,
      rpmLimit: editedFields.has('rpmLimit')
        ? scheduling.rpmLimit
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

function initialLimit(key: AccountLimitField) {
  const first = props.accounts[0]?.[key] ?? null
  if (props.accounts.every(account => account[key] === first))
    return accountLimitInput(first)
  mixedLimits.add(key)
  return ''
}

function editLimit(key: AccountLimitField) {
  mixedLimits.delete(key)
  editedFields.add(key)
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
    v-bind="dialogBusyProps(saving)"
    @closed="emit('closed')"
  >
    <ZForm ref="formElement" :model="form" :rules="rules" :validate-on-rule-change="false" scroll-to-error focus-on-error novalidate @submit="requestSave">
      <AccountSettingsFields
        v-model:concurrency-limit="concurrencyLimit"
        v-model:rpm-limit="rpmLimit"
        v-model:weight="weight"
        v-model:model-access="modelAccess"
        v-model:selected-group-ids="selectedGroupIds"
        v-model:proxy-mode="proxyMode"
        v-model:proxy-id="proxyId"
        :mixed-limits="mixedLimits"
        preserve-model-access
        :show-scheduling="false"
        :model-account="catalogAccount"
        :provider="provider"
        :groups="groups"
        :groups-loading="groupsLoading"
        :disabled="saving"
        @edit-limit="editLimit"
        @catalog-refreshed="emit('catalogRefreshed')"
      />
    </ZForm>

    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton
        type="primary"
        :loading="saving"
        :disabled="saveDisabled"
        @click="requestSave"
      >
        {{ t('common.actions.save') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
