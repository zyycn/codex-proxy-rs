<script setup lang="ts">
import type { Account } from '@/api'

import { useTableColumns, ZCard, ZCheckbox, ZConfirmDialog, ZIconButton, ZPageHeader, ZPagination, ZPopover, ZTable, ZTableColumnSettings } from '@codex-proxy/ui'

import { CalendarClock, ChevronDown } from '@lucide/vue'
import { useElementSize } from '@vueuse/core'
import { computed, shallowRef, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import LastUsedAtCell from '@/components/LastUsedAtCell.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { useAccountGroupCatalog } from '@/composables/useAccountGroupCatalog'
import { accountIdentityLabel } from '@/utils/accountIdentity'
import AccountConcurrencyModal from './components/account-concurrency-modal/index.vue'
import AccountConnectionTestModal from './components/account-connection-test-modal/index.vue'
import AccountCreateModal from './components/account-create-modal/index.vue'
import AccountImportTasks from './components/account-import-tasks/index.vue'
import AccountQuotaPanel from './components/account-quota-panel/index.vue'
import AccountQuotaSummaryCell from './components/account-quota-summary-cell/index.vue'
import AccountSchedule from './components/account-schedule/index.vue'
import AccountStatusBadge from './components/account-status-badge/index.vue'
import AccountBatchEditModal from './components/AccountBatchEditModal.vue'
import AccountEditModal from './components/AccountEditModal.vue'
import AccountFilters from './components/AccountFilters.vue'
import AccountIdentityCell from './components/AccountIdentityCell.vue'
import AccountOverviewCards from './components/AccountOverviewCards.vue'
import AccountProxyCell from './components/AccountProxyCell.vue'
import AccountTableActions from './components/AccountTableActions.vue'
import AccountUsagePanel from './components/AccountUsagePanel.vue'
import { useAccountImportTasks } from './composables/useAccountImportTasks'
import { useAccountMutations } from './composables/useAccountMutations'
import { useAccountsQuery } from './composables/useAccountsQuery'
import { useAccountsTable } from './composables/useAccountsTable'
import { accountColumns } from './constants'

const { t } = useI18n({ useScope: 'global' })

const concurrencyAccount = shallowRef<Account | null>(null)
const showSchedule = shallowRef(false)
const showConcurrency = shallowRef(false)
function openConcurrency(account: Account) {
  concurrencyAccount.value = account
  showConcurrency.value = true
}

const createModal = useTemplateRef('createModal')
const connectionTest = useTemplateRef('connectionTest')
const editingAccount = shallowRef<Account>()
const batchAccounts = shallowRef<Account[]>()
const { visibleColumns, columnOptions, setColumnVisible, setColumnOrder, resetColumns } = useTableColumns(accountColumns, 'accounts')
const { width: tableWidth } = useElementSize(useTemplateRef<HTMLElement>('tableArea'))
const tableColumns = computed(() => {
  const columns = visibleColumns.value
  if (!tableWidth.value)
    return columns

  // 账号列按两侧固定列之间的空间截断，避免操作按钮盖住账号名和旗子
  const controlWidth = tableWidth.value < 320
    ? 28
    : 32
  const widths: Record<string, number> = tableWidth.value < 448
    ? { expander: controlWidth, selection: controlWidth }
    : {}
  if (tableWidth.value < 352)
    widths.actions = 116
  let available = tableWidth.value
  for (const column of columns) {
    if (column.sticky)
      available -= widths[column.key] ?? column.basisWidth
  }
  const identity = columns.find(column => column.key === 'identity')
  if (identity && available < identity.basisWidth)
    widths.identity = Math.max(104, available)
  return columns.map(column => widths[column.key]
    ? { ...column, width: widths[column.key] }
    : column)
})
const {
  loading,
  accounts,
  loadAccounts,
  refreshAccountsSilently,
  searchQuery,
  providerQuery,
  statusQuery,
  groupQuery,
  sort,
  accountSummary,
  accountPagination,
  replaceAccount,
  handlePageChange,
  handlePageSizeChange,
  handleSortChange,
} = useAccountsQuery()

const {
  groups,
  loading: groupsLoading,
  loadGroups,
} = useAccountGroupCatalog()

const {
  selectedIds,
  selectedAccountsById,
  getSelectedAccounts,
  expandedAccountIds,
  allSelected,
  indeterminate,
  selectedRowKeys,
  expandedRowKeys,
  toggleSelection,
  toggleExpanded,
  toggleAll,
} = useAccountsTable(accounts)

function reloadAccountsAndGroups() {
  return Promise.all([
    loadAccounts(),
    loadGroups(),
  ])
}

function finishBatchEdit() {
  selectedIds.value = new Set()
  void reloadAccountsAndGroups()
}

const importTasks = useAccountImportTasks({ reload: reloadAccountsAndGroups })
const {
  open: showImportTasks,
  tasks: recentImportTasks,
  selectedId: importTaskId,
  detail: importTaskDetail,
  loading: loadingImportTasks,
  stopping: stoppingImportTask,
  error: importTaskError,
  activeCount: activeImportCount,
} = importTasks

const {
  showDeleteModal,
  showSingleDeleteModal,
  pendingDeleteAccount,
  deleteCount,
  recoveringAccountIds,
  refreshingAccountIds,
  refreshingQuotaAccountIds,
  downloadingCatalogAccountIds,
  togglingSchedulingAccountIds,
  deletingAccount,
  batchDeleting,
  exportingAccounts,
  exportDisabledReason,
  requestDeleteAccount,
  handleDelete,
  handleBatchDelete,
  handleExportAccounts,
  handleDownloadModelCatalog,
  handleRecover,
  handleRefresh,
  handleRefreshQuota,
  handleQuotaReset,
  handleToggleScheduling,
} = useAccountMutations({
  accounts,
  selectedIds,
  selectedAccountsById,
  getSelectedAccounts,
  reload: reloadAccountsAndGroups,
  replaceAccount,
})
</script>

<template>
  <div class="@container/page flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('navigation.accounts')"
      :description="t('accounts.page.description')"
    />

    <AccountOverviewCards :summary="accountSummary" />

    <ZCard
      class="mt-4 flex min-h-min flex-1 basis-0 flex-col"
    >
      <template #header>
        <AccountFilters
          v-model:search="searchQuery"
          v-model:status="statusQuery"
          v-model:provider="providerQuery"
          v-model:group="groupQuery"
          :groups="groups"
          :groups-loading="groupsLoading"
          :selected-count="selectedIds.size"
          :batch-deleting="batchDeleting"
          :exporting-accounts="exportingAccounts"
          :export-disabled-reason="exportDisabledReason"
          :has-import-tasks="recentImportTasks.length > 0"
          :active-import-count="activeImportCount"
          @import-tasks="showImportTasks = true"
          @delete-selected="showDeleteModal = true"
          @export-selected="handleExportAccounts"
          @create="createModal?.open()"
          @edit-selected="batchAccounts = getSelectedAccounts()"
        >
          <template #actions>
            <ZPopover trigger="hover" placement="top" role="tooltip">
              <template #reference="{ close }">
                <ZIconButton variant="plain" :aria-label="t('accounts.schedule.entry')" aria-haspopup="dialog" :aria-expanded="showSchedule" @click="close(); showSchedule = true">
                  <CalendarClock class="size-4.5" aria-hidden="true" />
                </ZIconButton>
              </template>
              <div class="px-3 py-2 text-z-xs">
                {{ t('accounts.schedule.entry') }}
              </div>
            </ZPopover>
            <ZTableColumnSettings
              :options="columnOptions"
              @change="setColumnVisible"
              @reorder="setColumnOrder"
              @reset="resetColumns"
            />
          </template>
        </AccountFilters>
      </template>

      <template #body>
        <div ref="tableArea" class="flex h-full min-h-0 flex-col max-[22.5rem]:-mx-4">
          <!-- 表格行数不参与卡片最小高度计算，让筛选栏换行时仍有空间滚动列表 -->
          <ZTable
            class="min-h-100 flex-1 [--z-table-row-height:72px] contain-size @lg/page:min-h-48"
            :columns="tableColumns"
            :data="accounts"
            :loading="loading"
            :selected-row-keys="selectedRowKeys"
            :expanded-row-keys="expandedRowKeys"
            :sort="sort"
            :empty-text="t('accounts.page.noAccountDataYet')"
            @sort-change="handleSortChange"
          >
            <template #expander="{ row }">
              <ZIconButton
                size="small"
                class="size-6! rounded-md! hover:bg-z-bg-text-hover!"
                :aria-label="expandedAccountIds.has(row.id) ? t('accounts.page.collapseStatistics') : t('accounts.page.expandStatistics')"
                :aria-expanded="expandedAccountIds.has(row.id)"
                @click.stop="toggleExpanded(row.id)"
              >
                <ChevronDown
                  class="size-3.5 transition-transform"
                  :class="expandedAccountIds.has(row.id) ? '' : '-rotate-90'"
                />
              </ZIconButton>
            </template>

            <template #header-selection>
              <ZCheckbox
                :model-value="allSelected"
                :indeterminate="indeterminate"
                :aria-label="t('accounts.page.selectAccountOnCurrentPage')"
                @update:model-value="toggleAll"
              />
            </template>

            <template #selection="{ row }">
              <ZCheckbox
                :model-value="selectedIds.has(row.id)"
                :aria-label="t('accounts.page.selectAccount')"
                @update:model-value="toggleSelection(row.id)"
              />
            </template>

            <template #identity="{ row }">
              <AccountIdentityCell :account="row" :schedule-duty="row.scheduleDuty" :daybreak="row.daybreak" show-notes />
            </template>

            <template #provider="{ row }">
              <ProviderIconGroup
                icon-hints
                :platform-icon="row.platformIcon" :provider="row.provider"
                :authentication-kind="row.authenticationKind"
              />
            </template>

            <template #outboundProxy="{ row }">
              <AccountProxyCell :proxy="row.outboundProxySummary" :endpoint="row.outboundProxyEndpoint" />
            </template>

            <template #status="{ row }">
              <AccountStatusBadge
                :quota="row.quota"
                :status="row.status"
                :error-reason="row.errorReason"
                :error-message="row.errorMessage"
                :rate-limit-recovery-display="row.quota.rateLimitRecoveryDisplay"
                :rate-limit-reason="row.quota.rateLimitReason"
                :protection-rules="row.quota.protectionRules"
                :recovery-probe-required="row.quota.recoveryProbeRequired"
                :next-refresh-at="row.nextRefreshAt"
                :next-refresh-at-display="row.nextRefreshAtDisplay"
              />
            </template>

            <template #planType="{ row }">
              <div class="-mx-3 flex min-w-0 justify-center">
                <AccountPlanBadge wrap :upstream="row.upstream" :authentication-kind="row.authenticationKind" :plan-type="row.planType" :plan-type-display="row.planTypeDisplay" />
              </div>
            </template>

            <template #header-usage="{ column }">
              <span :title="t('accounts.fields.usageSort')">{{ column.label }}</span>
            </template>

            <template #usage="{ row }">
              <AccountQuotaSummaryCell :account="row" @show-concurrency="openConcurrency(row)" />
            </template>

            <template #groups="{ row }">
              <div class="flex w-full justify-center">
                <AccountGroupMarks :groups="row.groups" />
              </div>
            </template>

            <template #lastUsedAt="{ row }">
              <LastUsedAtCell :value="row.usage.lastUsedAt" />
            </template>

            <template #actions="{ row }">
              <AccountTableActions
                :account="row"
                :deleting="deletingAccount"
                :downloading-catalog="downloadingCatalogAccountIds.has(row.id)"
                :recovering="recoveringAccountIds.has(row.id)"
                :refreshing="refreshingAccountIds.has(row.id)"
                :testing="connectionTest?.testingAccountId === row.id"
                :toggling-scheduling="togglingSchedulingAccountIds.has(row.id)"
                @edit="editingAccount = $event"
                @delete="requestDeleteAccount"
                @download-model-catalog="handleDownloadModelCatalog"
                @recover="handleRecover"
                @refresh="handleRefresh"
                @reauthorize="createModal?.reauthorize($event)"
                @test="connectionTest?.open($event)"
                @toggle-scheduling="handleToggleScheduling"
              />
            </template>

            <template #expanded="{ row }">
              <div class="grid items-stretch gap-3 p-4 lg:grid-cols-[1.05fr_2.45fr] xl:h-77.5">
                <AccountQuotaPanel
                  :account="row"
                  :refreshing="refreshingQuotaAccountIds.has(row.id)"
                  @account-updated="void replaceAccount($event)"
                  @quota-reset="handleQuotaReset"
                  @refresh-quota="handleRefreshQuota"
                />
                <AccountUsagePanel :account="row" />
              </div>
            </template>
          </ZTable>
          <ZPagination
            v-bind="accountPagination"
            :disabled="loading"
            @current-change="handlePageChange"
            @size-change="handlePageSizeChange"
          />
        </div>
      </template>
    </ZCard>

    <AccountSchedule v-if="showSchedule" v-model="showSchedule" @saved="refreshAccountsSilently" />
    <AccountConcurrencyModal v-model="showConcurrency" :account="concurrencyAccount" />

    <AccountConnectionTestModal ref="connectionTest" @completed="refreshAccountsSilently" />

    <AccountImportTasks
      v-model="showImportTasks"
      :tasks="recentImportTasks"
      :selected-id="importTaskId"
      :detail="importTaskDetail"
      :loading="loadingImportTasks"
      :stopping="stoppingImportTask"
      :error="importTaskError"
      @select="importTasks.select"
      @stop="importTasks.stop"
      @closed="importTasks.refresh(true)"
      @view-accounts="showImportTasks = false; loadAccounts()"
    />

    <AccountCreateModal
      ref="createModal"
      :groups="groups"
      :groups-loading="groupsLoading"
      :reload="reloadAccountsAndGroups"
      @import-task-created="importTasks.created"
    />

    <AccountEditModal
      v-if="editingAccount"
      :account="editingAccount"
      :groups="groups"
      :groups-loading="groupsLoading"
      @catalog-refreshed="refreshAccountsSilently"
      @saved="reloadAccountsAndGroups"
      @closed="editingAccount = undefined"
    />

    <AccountBatchEditModal
      v-if="batchAccounts"
      :accounts="batchAccounts"
      :groups="groups"
      :groups-loading="groupsLoading"
      @catalog-refreshed="refreshAccountsSilently"
      @saved="finishBatchEdit"
      @failed="loadAccounts()"
      @closed="batchAccounts = undefined"
    />

    <ZConfirmDialog
      v-model="showDeleteModal"
      :title="t('common.actions.delete')"
      :description="t('accounts.page.deleteDescription')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="batchDeleting"
      @confirm="handleBatchDelete"
    >
      <p class="m-0">
        {{ t('accounts.page.batchDeleteDescription', { count: deleteCount }) }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showSingleDeleteModal"
      :title="t('accounts.actions.deleteAccount')"
      :description="t('accounts.page.deleteDescription')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="deletingAccount"
      @confirm="handleDelete"
    >
      <p class="m-0 wrap-anywhere">
        {{ t('accounts.page.delete', { value: pendingDeleteAccount ? accountIdentityLabel(pendingDeleteAccount) : t('accounts.page.thisAccount') }) }}
      </p>
    </ZConfirmDialog>
  </div>
</template>
