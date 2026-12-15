<script setup lang="ts">
import type { Account, AccountGroupRef } from '@/api'
import type { AccountConnectionForm } from '@/providers/accounts'
import { ZButton, ZDialog, ZForm } from '@codex-proxy/ui'
import { computed, reactive, shallowRef, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { updateAccount } from '@/api'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { notification as ZNotification } from '@/plugins/notification'
import { providerAccounts } from '@/providers/accounts'
import { useAccountSettingsFormRules } from '../composables/useAccountSettingsFormRules'
import { accountNameUpdate } from '../utils/accountName'
import { accountSchedulingValues, concurrencyLimitInput } from '../utils/schedulingForm'
import AccountIdentityCell from './AccountIdentityCell.vue'
import AccountSettingsFields from './AccountSettingsFields.vue'

const props = defineProps<{
  account: Account
  groups: AccountGroupRef[]
  groupsLoading: boolean
}>()

const emit = defineEmits<{
  catalogRefreshed: []
  saved: []
  closed: []
}>()

const { t } = useI18n({ useScope: 'global' })
const open = shallowRef(true)
const { loading: saving, run } = useAsyncAction()
const draft = reactive({
  name: props.account.name,
  notes: props.account.notes ?? '',
  platformIcon: props.account.platformIcon ?? undefined,
  enabled: props.account.enabled,
  concurrencyLimit: concurrencyLimitInput(props.account.concurrencyLimit),
  perKeyConcurrencyLimit: concurrencyLimitInput(props.account.perKeyConcurrencyLimit),
  weight: String(props.account.weight),
  modelAccess: {
    ...props.account.modelAccess,
    models: [...props.account.modelAccess.models],
  },
  proxyMode: 'preserve',
  proxyId: '',
  selectedGroupIds: props.account.groups.map(group => group.id),
})
const connectionComponent = computed(() => {
  const editor = providerAccounts(props.account.provider)?.connectionEditor
  return editor?.authenticationKinds.includes(props.account.authenticationKind)
    ? editor.component
    : undefined
})
const connection = useTemplateRef<AccountConnectionForm>('connectionEditor')
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = computed(() => ({ ...draft, connection: connection.value?.formModel }))
const rules = useAccountSettingsFormRules(() => form.value, {
  savedName: () => props.account.name,
})
const saveDisabled = computed(() => props.groupsLoading || (!!connectionComponent.value && !connection.value?.canSave))

async function requestSave() {
  if (saving.value || saveDisabled.value || !await formRef.value?.validate().catch(() => false))
    return

  const { account } = props
  const scheduling = accountSchedulingValues(
    draft.concurrencyLimit,
    draft.perKeyConcurrencyLimit,
    draft.weight,
  )
  await run(async () => {
    await updateAccount({
      connection: connection.value?.change,
      platformIcon: draft.platformIcon === (account.platformIcon ?? undefined)
        ? undefined
        : draft.platformIcon ?? '',
      accountId: account.id,
      name: accountNameUpdate(draft.name, account.name),
      notes: draft.notes,
      outboundProxyId: draft.proxyMode === 'preserve'
        ? undefined
        : draft.proxyMode === 'deployment'
          ? ''
          : draft.proxyId.trim(),
      enabled: draft.enabled,
      concurrencyLimit: scheduling.concurrencyLimit,
      perKeyConcurrencyLimit: scheduling.perKeyConcurrencyLimit,
      weight: scheduling.weight,
      modelAccess: draft.modelAccess,
      groupIds: [
        ...new Set(draft.selectedGroupIds),
      ],
    })
    open.value = false
    ZNotification.success({
      message: t('accounts.editor.saved'),
    })
    emit('saved')
  })
}
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="t('accounts.editor.title')"
    width="52rem"
    :show-close="!saving" :close-on-click-modal="!saving" :close-on-press-escape="!saving"
    @closed="emit('closed')"
  >
    <ZForm ref="formElement" :model="form" :rules="rules" :validate-on-rule-change="false" scroll-to-error focus-on-error novalidate @submit="requestSave">
      <div
        class="flex flex-wrap items-center justify-between gap-4 rounded-z bg-z-fill-quaternary px-4 py-3.5"
      >
        <AccountIdentityCell
          class="min-w-0 flex-1"
          :account="account"
          size="lg"
          show-notes
        />
        <div class="flex shrink-0 items-center gap-3">
          <AccountPlanBadge :upstream="account.upstream" :authentication-kind="account.authenticationKind" :plan-type="account.planType" :plan-type-display="account.planTypeDisplay" size="sm" />
          <ProviderIconGroup
            :platform-icon="account.platformIcon" :provider="account.provider"
            :authentication-kind="account.authenticationKind"
          />
        </div>
      </div>

      <AccountSettingsFields
        v-model:name="draft.name"
        v-model:notes="draft.notes"
        v-model:platform-icon="draft.platformIcon"
        v-model:enabled="draft.enabled"
        v-model:concurrency-limit="draft.concurrencyLimit"
        v-model:per-key-concurrency-limit="draft.perKeyConcurrencyLimit"
        v-model:weight="draft.weight"
        v-model:model-access="draft.modelAccess"
        v-model:selected-group-ids="draft.selectedGroupIds"
        v-model:proxy-mode="draft.proxyMode"
        v-model:proxy-id="draft.proxyId"
        :groups="groups"
        :groups-loading="groupsLoading"
        :disabled="saving"
        :show-scheduling="false"
        :connection-shares-scheduling-row="!!connectionComponent && providerAccounts(account.provider)?.connectionEditor?.sharesSchedulingRow"
        show-platform-icon
        :current-proxy-id="account.outboundProxyId"
        :endpoint="account.outboundProxyEndpoint"
        :account-id="account.id"
        :provider="account.provider"
        @catalog-refreshed="emit('catalogRefreshed')"
      >
        <template v-if="connectionComponent" #connection>
          <component
            :is="connectionComponent"
            :key="account.id"
            ref="connectionEditor"
            :account="account"
            :open="open"
            :disabled="saving"
            v-bind="providerAccounts(account.provider)?.apiKeyFormProps"
          />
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
        :disabled="saveDisabled"
        @click="requestSave"
      >
        {{ t('common.actions.save') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
