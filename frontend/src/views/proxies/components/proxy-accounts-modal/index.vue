<script setup lang="ts">
import type { OutboundProxyAccount, OutboundProxyRecord } from '@/api'

import { defineTableColumns, ZButton, ZConfirmDialog, ZDialog, ZIconButton, ZInput, ZPagination, ZTable } from '@codex-proxy/ui'
import { Plus, Search, Unlink } from '@lucide/vue'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import SelectionBadge from '@/components/SelectionBadge.vue'
import { accountIdentityLabel } from '@/utils/accountIdentity'
import { dialogBusyProps } from '@/utils/dialog'
import { actionColumn } from '@/utils/table'
import ProxyAssignAccountsModal from './ProxyAssignAccountsModal.vue'
import { useProxyAccounts } from './useProxyAccounts'

const props = defineProps<{
  proxy: OutboundProxyRecord | null
}>()

const emit = defineEmits<{ changed: [] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const pendingIds = shallowRef<string[]>([])
const pendingName = shallowRef('')
const showRemove = shallowRef(false)
const showAssign = shallowRef(false)
const removeProxyName = shallowRef('')
const {
  accounts,
  loading,
  error,
  pagination,
  search,
  setPage,
  setPageSize,
  selectedIds,
  selectedRowKeys,
  tooManySelected,
  maximumAccounts,
  removing,
  removeAccounts,
  reloadAccounts,
} = useProxyAccounts({
  isOpen: () => open.value,
  proxyId: () => props.proxy?.id,
  onRemoved: () => emit('changed'),
})
const columns = computed(() => (defineTableColumns<OutboundProxyAccount>([
  {
    key: 'selection',
    type: 'selection',
    reserveSelection: true,
    selectable: () => !removing.value,
    label: t('proxies.accounts.selectPage'),
    formatter: (_, row) => t('proxies.assignment.selectAccount', {
      name: accountIdentityLabel(row),
    }),
    size: 'xs',
    align: 'center',
  },
  {
    key: 'identity',
    label: t('accounts.account'),
    kind: 'identity',
    size: '2xl',
  },
  {
    key: 'provider',
    label: t('proxies.accounts.platformType'),
    kind: 'custom',
    size: 'md',
    align: 'center',
  },
  {
    key: 'plan',
    label: t('proxies.accounts.subscription'),
    kind: 'custom',
    size: 'sm',
    align: 'center',
  },
  {
    key: 'groups',
    label: t('groups.group'),
    kind: 'custom',
    size: 'lg',
    align: 'center',
  },
  actionColumn(1),
])))
const rows = computed(() => accounts.value.map(account => ({
  ...account,
  planTypeDisplay: account.planTypeDisplay || '—',
})))
const description = computed(() => props.proxy
  ? props.proxy.name
  : undefined)
const emptyText = computed(() => error.value
  || (search.value.trim()
    ? t('proxies.accounts.noMatches')
    : t('proxies.accounts.empty')))
const tableHeight = computed(() => {
  // 空列表与少量账号保留最小高度，多行限制高度并在表格内滚动。
  const count = accounts.value.length || (loading.value
    ? Math.min(pagination.value.total || props.proxy?.accountCount || 0, pagination.value.pageSize)
    : 0)
  return `min(55dvh, max(20rem, min(30rem, ${44 + count * 64}px)))`
})

async function confirmRemove() {
  if (showRemove.value && await removeAccounts(pendingIds.value))
    showRemove.value = false
}

function requestRemove(account?: OutboundProxyAccount) {
  pendingIds.value = account
    ? [account.id]
    : [...selectedIds.value]
  pendingName.value = account
    ? accountIdentityLabel(account)
    : ''
  removeProxyName.value = props.proxy?.name ?? ''
  showRemove.value = true
}

function onAssigned() {
  emit('changed')
  void reloadAccounts()
}

watch([
  open,
  () => props.proxy?.id,
], () => {
  showRemove.value = false
  showAssign.value = false
})
</script>

<template>
  <ZDialog v-model="open" :title="t('proxies.accounts.linkAccount')" :description="description" width="52rem" v-bind="dialogBusyProps(removing)">
    <div class="flex min-h-0 flex-col">
      <div class="mb-4 flex shrink-0 flex-wrap items-center gap-3 pt-2">
        <ZInput v-model="search" class="min-w-0 flex-1 sm:max-w-80" :disabled="removing" :aria-label="t('proxies.accounts.searchAssociatedAccounts')" :placeholder="t('proxies.accounts.searchAccountNameOrEmail')">
          <template #prefix>
            <Search class="size-4.5 text-z-text-tertiary" />
          </template>
        </ZInput>
        <div v-if="selectedIds.size" class="ml-auto flex shrink-0 gap-2">
          <ZButton :disabled="removing" @click="selectedIds = new Set()">
            {{ t('common.actions.reset') }}
          </ZButton>
          <SelectionBadge v-slot="{ descriptionId }" :count="selectedIds.size" inset>
            <ZButton type="danger" plain :disabled="loading || removing || tooManySelected" :aria-describedby="descriptionId" @click="requestRemove()">
              {{ t('proxies.accounts.unlinkSelected') }}
            </ZButton>
          </SelectionBadge>
        </div>
        <ZButton v-else type="primary" class="ml-auto shrink-0" :disabled="removing || !proxy?.enabled" @click="showAssign = true">
          <template #icon>
            <Plus class="size-4" />
          </template>
          {{ t('proxies.assignment.title') }}
        </ZButton>
      </div>
      <ZTable :key="proxy?.id" v-model:selected-row-keys="selectedRowKeys" class="min-h-0 shrink-0 [--z-table-row-height:64px]" :style="{ height: tableHeight }" :columns="columns" :data="rows" :loading="loading" :empty-text="emptyText">
        <template #identity="{ row }">
          <AccountIdentityCell :account="row" />
        </template>
        <template #provider="{ row }">
          <ProviderIconGroup :platform-icon="row.platformIcon" :provider="row.provider" :authentication-kind="row.authenticationKind" />
        </template>
        <template #plan="{ row }">
          <AccountPlanBadge :upstream="row.upstream" :authentication-kind="row.authenticationKind" :plan-type="row.planType" :plan-type-display="row.planTypeDisplay" />
        </template>
        <template #groups="{ row }">
          <div class="flex justify-center">
            <AccountGroupMarks :groups="row.groups || []" />
          </div>
        </template>
        <template #actions="{ row }">
          <ZIconButton
            text
            size="small"
            :aria-label="t('proxies.accounts.removeAction')"
            :disabled="removing"
            @click="requestRemove(row)"
          >
            <Unlink class="size-3.5 text-z-error" />
          </ZIconButton>
        </template>
      </ZTable>
      <p v-if="tooManySelected" class="m-0 text-z-sm text-z-error-text" role="alert">
        {{ t('proxies.accounts.unlinkLimit', { count: maximumAccounts }) }}
      </p>
      <ZPagination v-bind="pagination" :disabled="loading || removing" @current-change="setPage" @size-change="setPageSize" />
    </div>
  </ZDialog>
  <ZConfirmDialog v-model="showRemove" :title="t('proxies.accounts.removeAssociatedAccount')" :confirm-text="t('proxies.accounts.remove')" destructive :loading="removing" @confirm="confirmRemove">
    <p class="m-0 wrap-break-word">
      {{ pendingName
        ? t('proxies.accounts.removeDescription', { name: pendingName, removeProxyName })
        : t('proxies.accounts.unlinkDescription', { count: pendingIds.length, removeProxyName }) }}
    </p>
  </ZConfirmDialog>
  <ProxyAssignAccountsModal v-model="showAssign" :proxy="proxy" @assigned="onAssigned" />
</template>
