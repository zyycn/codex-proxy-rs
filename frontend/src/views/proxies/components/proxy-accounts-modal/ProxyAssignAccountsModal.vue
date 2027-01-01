<script setup lang="ts">
import type { Account, OutboundProxyRecord } from '@/api'
import { defineTableColumns, ZButton, ZDialog, ZInput, ZPagination, ZTable } from '@codex-proxy/ui'
import { Search } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import AccountProxyCell from '@/components/AccountProxyCell.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import SelectionBadge from '@/components/SelectionBadge.vue'
import { accountIdentityLabel } from '@/utils/accountIdentity'
import { dialogBusyProps } from '@/utils/dialog'
import { useProxyAccountAssignment } from './useProxyAccountAssignment'

const props = defineProps<{ proxy: OutboundProxyRecord | null }>()
const emit = defineEmits<{ assigned: [] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const {
  accounts,
  loading,
  error,
  search,
  pagination,
  setPage,
  setPageSize,
  selectedIds,
  selectedRowKeys,
  tooManySelected,
  maximumAccounts,
  assigning,
  assign,
} = useProxyAccountAssignment({
  isOpen: () => open.value,
  proxy: () => props.proxy,
  onAssigned: () => emit('assigned'),
})
const columns = computed(() => defineTableColumns<Account>([
  {
    key: 'selection',
    type: 'selection',
    reserveSelection: true,
    selectable: row => !assigning.value && row.outboundProxyId !== props.proxy?.id,
    label: t('proxies.assignment.selectPage'),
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
  {
    key: 'outboundProxy',
    label: t('proxies.assignment.currentProxy'),
    kind: 'custom',
    size: '2xl',
  },
]))
const emptyText = computed(() => error.value || (search.value.trim()
  ? t('proxies.accounts.noMatches')
  : t('proxies.assignment.noAccounts')))

async function confirmAssignment() {
  if (await assign())
    open.value = false
}
</script>

<template>
  <ZDialog v-model="open" :title="t('proxies.assignment.title')" :description="proxy?.name" width="64rem" v-bind="dialogBusyProps(assigning)">
    <div class="flex min-h-0 flex-col gap-3">
      <div class="flex min-w-0 items-center gap-2 pt-2">
        <ZInput v-model="search" class="min-w-0 flex-1 sm:w-80 sm:flex-none" :disabled="assigning" :aria-label="t('proxies.assignment.searchAccounts')" :placeholder="t('proxies.accounts.searchAccountNameOrEmail')">
          <template #prefix>
            <Search class="size-4.5 text-z-text-tertiary" />
          </template>
        </ZInput>
        <div v-if="selectedIds.size" class="ml-auto flex shrink-0 gap-2">
          <ZButton type="danger" plain :disabled="assigning" @click="selectedIds = new Set()">
            {{ t('common.actions.reset') }}
          </ZButton>
          <SelectionBadge v-slot="{ descriptionId }" :count="selectedIds.size" inset>
            <ZButton type="primary" :loading="assigning" :disabled="!proxy?.enabled || tooManySelected" :aria-describedby="descriptionId" @click="confirmAssignment">
              {{ t('proxies.assignment.assignAction') }}
            </ZButton>
          </SelectionBadge>
        </div>
      </div>
      <ZTable v-model:selected-row-keys="selectedRowKeys" class="min-h-0 shrink-0 [--z-table-row-height:56px]" :style="{ height: 'min(50dvh, 28rem)' }" :columns="columns" :data="accounts" :loading="loading" :empty-text="emptyText">
        <template #identity="{ row }">
          <AccountIdentityCell :account="row" :show-notes="!row.email" />
        </template>
        <template #provider="{ row }">
          <ProviderIconGroup :platform-icon="row.platformIcon" :provider="row.provider" :authentication-kind="row.authenticationKind" />
        </template>
        <template #plan="{ row }">
          <AccountPlanBadge :upstream="row.upstream" :authentication-kind="row.authenticationKind" :plan-type="row.planType" :plan-type-display="row.planTypeDisplay || '—'" />
        </template>
        <template #groups="{ row }">
          <div class="flex justify-center">
            <AccountGroupMarks :groups="row.groups" />
          </div>
        </template>
        <template #outboundProxy="{ row }">
          <AccountProxyCell :proxy="row.outboundProxySummary" :endpoint="row.outboundProxyEndpoint">
            <template #reference="{ open: visible, id, nameText, label }">
              <button
                type="button" class="max-w-full cursor-help truncate rounded-z-sm border-0 bg-transparent p-0 text-left text-z-sm focus-visible:outline-2 focus-visible:outline-z-control-outline"
                :class="row.outboundProxyId === proxy?.id ? 'text-z-success-text' : 'text-z-text-secondary'"
                :aria-expanded="visible" :aria-describedby="visible ? id : undefined"
              >
                <span aria-hidden="true">{{ nameText }}</span>
                <span class="sr-only">{{ label }} <template v-if="row.outboundProxyId === proxy?.id">{{ t('proxies.assignment.alreadyAssigned') }}</template></span>
              </button>
            </template>
          </AccountProxyCell>
        </template>
      </ZTable>
      <p v-if="tooManySelected" class="m-0 text-z-sm text-z-error-text" role="alert">
        {{ t('proxies.assignment.selectionLimit', { count: maximumAccounts }) }}
      </p>
    </div>
    <template #footer>
      <ZPagination v-bind="pagination" class="mt-0! w-full" :disabled="loading || assigning" @current-change="setPage" @size-change="setPageSize" />
    </template>
  </ZDialog>
</template>
