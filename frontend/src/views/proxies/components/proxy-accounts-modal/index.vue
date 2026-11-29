<script setup lang="ts">
import type { OutboundProxyAccount, OutboundProxyRecord } from '@/api'

import { defineTableColumns, ZButton, ZConfirmDialog, ZDialog, ZIconButton, ZInput, ZPagination, ZTable } from '@codex-proxy/ui'
import { Plus, Search, Unlink } from '@lucide/vue'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { stablePresetVisualToneClass } from '@/utils/color'
import ProxyAssignAccountsModal from './ProxyAssignAccountsModal.vue'
import { useProxyAccounts } from './useProxyAccounts'

const props = defineProps<{
  proxy: OutboundProxyRecord | null
}>()

const emit = defineEmits<{ changed: [] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ required: true })
const pendingRemove = shallowRef<OutboundProxyAccount | null>(null)
const showRemove = shallowRef(false)
const showAssign = shallowRef(false)
const removeProxyName = shallowRef('')
const { accounts, loading, error, pagination, search, setPage, setPageSize, removing, removeAccount, reloadAccounts } = useProxyAccounts({
  isOpen: () => open.value,
  proxyId: () => props.proxy?.id,
  onRemoved: () => emit('changed'),
})
const columns = computed(() => (defineTableColumns<OutboundProxyAccount>([
  {
    key: 'identity',
    label: t('accounts.account'),
    kind: 'identity',
    size: '3xl',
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
    key: 'actions',
    label: t('common.fields.actions'),
    kind: 'actions',
    size: 'xs',
    align: 'center',
  },
])))
const rows = computed(() => accounts.value.map(account => ({
  ...account,
  displayName: account.email && account.name === account.email
    ? account.email.split('@')[0]
    : account.name,
  initial: Array.from(account.name.trim())[0]?.toUpperCase() || '—',
  avatarTone: stablePresetVisualToneClass(account.id),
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
  const account = pendingRemove.value
  if (showRemove.value && account && await removeAccount(account.id))
    showRemove.value = false
}

function requestRemove(account: OutboundProxyAccount) {
  pendingRemove.value = account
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
  <ZDialog v-model="open" :title="t('proxies.accounts.linkAccount')" :description="description" width="48rem" :show-close="!removing" :close-on-click-modal="!removing" :close-on-press-escape="!removing">
    <div class="flex min-h-0 flex-col">
      <div class="mb-4 flex shrink-0 flex-wrap items-center gap-3">
        <ZInput v-model="search" class="min-w-0 flex-1 sm:max-w-80" :disabled="removing" :aria-label="t('proxies.accounts.searchAssociatedAccounts')" :placeholder="t('proxies.accounts.searchAccountNameOrEmail')">
          <template #prefix>
            <Search class="size-4.5 text-z-text-tertiary" />
          </template>
        </ZInput>
        <ZButton type="primary" class="ml-auto shrink-0" :disabled="removing || !proxy?.enabled" @click="showAssign = true">
          <template #icon>
            <Plus class="size-4" />
          </template>
          {{ t('proxies.assignment.title') }}
        </ZButton>
      </div>
      <p v-if="proxy && !proxy.enabled" class="mt-0 mb-3 text-z-xs text-z-text-secondary">
        {{ t('proxies.assignment.enableFirst') }}
      </p>
      <ZTable :key="proxy?.id" class="min-h-0 shrink-0 [--z-table-row-height:64px]" :style="{ height: tableHeight }" :columns="columns" :data="rows" :loading="loading" :empty-text="emptyText">
        <template #identity="{ row }">
          <div class="flex min-w-0 items-center gap-3">
            <span class="inline-flex size-9 shrink-0 items-center justify-center rounded-lg text-z font-extrabold" :class="row.avatarTone" aria-hidden="true">
              {{ row.initial }}
            </span>
            <div class="min-w-0 flex-1">
              <div class="truncate text-z font-heavy text-z-text" :title="row.name">
                {{ row.displayName }}
              </div>
              <div v-if="row.email" class="mt-0.5 truncate font-mono text-z-xs font-emphasis text-z-text-quaternary" :title="row.email">
                {{ row.email }}
              </div>
            </div>
          </div>
        </template>
        <template #provider="{ row }">
          <ProviderIconGroup :platform-icon="row.platformIcon" :provider="row.provider" :authentication-kind="row.authenticationKind" />
        </template>
        <template #plan="{ row }">
          <AccountPlanBadge :upstream="row.upstream" :authentication-kind="row.authenticationKind" :plan-type="row.planType" :plan-type-display="row.planTypeDisplay || '—'" />
        </template>
        <template #groups="{ row }">
          <div class="flex justify-center">
            <AccountGroupMarks :groups="row.groups || []" />
          </div>
        </template>
        <template #actions="{ row }">
          <ZIconButton
            size="small"
            :aria-label="t('proxies.accounts.removeAction')"
            :disabled="removing"
            :loading="removing && pendingRemove?.id === row.id"
            @click="requestRemove(row)"
          >
            <Unlink class="size-3.5 text-z-error" />
          </ZIconButton>
        </template>
      </ZTable>
      <ZPagination v-bind="pagination" :disabled="loading || removing" @current-change="setPage" @size-change="setPageSize" />
    </div>
  </ZDialog>
  <ZConfirmDialog v-model="showRemove" :title="t('proxies.accounts.removeAssociatedAccount')" :confirm-text="t('proxies.accounts.remove')" :loading="removing" @confirm="confirmRemove">
    <p class="m-0 wrap-break-word">
      {{ t('proxies.accounts.removeDescription', { name: pendingRemove?.name, removeProxyName }) }}
    </p>
  </ZConfirmDialog>
  <ProxyAssignAccountsModal v-model="showAssign" :proxy="proxy" @assigned="onAssigned" />
</template>
