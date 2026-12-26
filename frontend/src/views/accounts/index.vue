<script setup lang="ts">
import type { Account } from '@/api'

import { ZCard, ZConfirmDialog, ZIconButton, ZPageHeader, ZPagination, ZTable, ZTableColumnSettings, ZTooltip } from '@codex-proxy/ui'

import { CalendarClock, RefreshCw } from '@lucide/vue'
import { useElementSize } from '@vueuse/core'
import { computed, shallowRef, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import LastUsedAtCell from '@/components/LastUsedAtCell.vue'
import ProviderIconGroup from '@/components/ProviderIconGroup.vue'
import { useAccountGroupCatalog } from '@/composables/useAccountGroupCatalog'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useTableColumnSettings } from '@/composables/useTableColumnSettings'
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
import AccountExpandButton from './components/AccountExpandButton.vue'
import AccountFilters from './components/AccountFilters.vue'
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
const { visibleColumns, columnOptions, setColumnVisible, setColumnOrder, resetColumns } = useTableColumnSettings(accountColumns, 'accounts')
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
  sortState,
  accountSummary,
  accountPagination,
  refreshScheduling,
  replaceAccount,
  handlePageChange,
  handlePageSizeChange,
} = useAccountsQuery(visibleColumns)

const refreshIcon = useTemplateRef('refreshIcon')
const { loading: refreshing, run: runRefresh } = useAsyncAction()
function refreshAccounts() {
  return runRefresh(async () => {
    await loadAccounts({ background: true })

    // 数据立即更新，图标按实际动画进度转完当前圈再停。
    const spin = refreshIcon.value?.getAnimations()[0]
    if (!spin?.effect)
      return
    const { currentIteration, progress } = spin.effect.getComputedTiming()
    if (currentIteration && progress === 0)
      return
    spin.effect.updateTiming({ iterations: (currentIteration ?? 0) + 1 })
    await spin.finished.catch(() => undefined)
  })
}

const {
  groups,
  loading: groupsLoading,
  loadGroups,
} = useAccountGroupCatalog()

const {
  selectedIds,
  selectedAccountsById,
  getSelectedAccounts,
  selectedRowKeys,
  expandedRowKeys,
  toggleExpanded,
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
  schedulingSelected,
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
  handleSetScheduling,
} = useAccountMutations({
  accounts,
  selectedIds,
  selectedAccountsById,
  getSelectedAccounts,
  reload: reloadAccountsAndGroups,
  refreshScheduling,
  replaceAccount,
})
</script>

<template>
  <div class="@container/page flex min-h-(--page-height)! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('navigation.accounts')"
      :description="t('accounts.page.description')"
    />

    <AccountOverviewCards :summary="accountSummary" />

    <ZCard class="mt-4 grow">
      <template #header>
        <AccountFilters
          v-model:search="searchQuery"
          v-model:status="statusQuery"
          v-model:provider="providerQuery"
          v-model:group="groupQuery"
          :groups="groups"
          :groups-loading="groupsLoading"
          :selected-count="selectedIds.size"
          :scheduling-selected="schedulingSelected"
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
          @set-selected-scheduling="handleSetScheduling('selected', $event)"
        >
          <template #actions>
            <ZTooltip v-slot="{ close }" placement="top" effect="light" :offset="6" :show-after="400" :content="t('common.actions.refresh')">
              <ZIconButton plain :aria-label="t('common.actions.refresh')" :loading="refreshing" :disabled="loading" @click="close(); refreshAccounts()">
                <template #loading>
                  <span ref="refreshIcon" class="inline-flex motion-safe:animate-spin">
                    <RefreshCw class="size-4.5" aria-hidden="true" />
                  </span>
                </template>
                <RefreshCw class="size-4.5" aria-hidden="true" />
              </ZIconButton>
            </ZTooltip>
            <ZTooltip v-slot="{ close }" placement="top" effect="light" :offset="6" :show-after="400" :content="t('accounts.schedule.entry')">
              <ZIconButton plain :aria-label="t('accounts.schedule.entry')" aria-haspopup="dialog" :aria-expanded="showSchedule" @click="close(); showSchedule = true">
                <CalendarClock class="size-4.5" aria-hidden="true" />
              </ZIconButton>
            </ZTooltip>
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
        <div ref="tableArea" class="flex min-h-0 flex-1 flex-col max-[22.5rem]:-mx-4">
          <!-- 表格行数不参与卡片最小高度计算，让筛选栏换行时仍有空间滚动列表 -->
          <ZTable
            v-model:selected-row-keys="selectedRowKeys"
            v-model:sort-state="sortState"
            class="min-h-100 flex-1 [--z-table-row-height:72px] contain-size @lg/page:min-h-48"
            :columns="tableColumns"
            :data="accounts"
            :loading="loading"
            :expanded-row-keys="expandedRowKeys"
            :empty-text="t('accounts.page.noAccountDataYet')"
          >
            <template #expander="{ row }">
              <AccountExpandButton :account-id="row.id" :expanded-ids="expandedRowKeys" @toggle="toggleExpanded" />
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
                @toggle-scheduling="handleSetScheduling($event, !$event.enabled)"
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

    <AccountConnectionTestModal ref="connectionTest" :accounts="accounts" @completed="refreshAccountsSilently" />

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
