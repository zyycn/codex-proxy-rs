<script setup lang="ts">
import type { ApiKey } from '@/api'

import { ZCard, ZCheckbox, ZConfirmDialog, ZPageHeader, ZPagination, ZTable } from '@codex-proxy/ui'
import { ref, shallowRef, watch } from 'vue'

import { useI18n } from 'vue-i18n'
import AccountGroupMarks from '@/components/AccountGroupMarks.vue'
import ApiKeyConfigModal from '@/components/api-key-config-modal/index.vue'
import ClientImportModal from '@/components/ClientImportModal.vue'
import LastUsedAtCell from '@/components/LastUsedAtCell.vue'
import { useAccountGroupCatalog } from '@/composables/useAccountGroupCatalog'
import { usePageSelection } from '@/composables/usePageSelection'
import ApiKeyActions from './components/ApiKeyActions.vue'
import ApiKeyBatchEditModal from './components/ApiKeyBatchEditModal.vue'
import ApiKeyBudgetCell from './components/ApiKeyBudgetCell.vue'
import ApiKeyBudgetResetModal from './components/ApiKeyBudgetResetModal.vue'
import ApiKeyCreatedModal from './components/ApiKeyCreatedModal.vue'
import ApiKeyFilters from './components/ApiKeyFilters.vue'
import ApiKeyFormModal from './components/ApiKeyFormModal.vue'
import ApiKeyPrefixCell from './components/ApiKeyPrefixCell.vue'
import ApiKeyStatisticsModal from './components/ApiKeyStatisticsModal.vue'
import ApiKeyStatusBadge from './components/ApiKeyStatusBadge.vue'
import { useApiKeyEditor } from './composables/useApiKeyEditor'
import { useApiKeyMutations } from './composables/useApiKeyMutations'
import { useApiKeysQuery } from './composables/useApiKeysQuery'
import { useApiKeyUse } from './composables/useApiKeyUse'
import { apiKeyColumns } from './constants'

const { t } = useI18n({ useScope: 'global' })

const selectedIds = ref<Set<string>>(new Set())
const showBatchEdit = shallowRef(false)
const batchKeys = shallowRef<ApiKey[]>([])
const showBudgetResetModal = shallowRef(false)
const statisticsKey = shallowRef<ApiKey | null>(null)
const resettingKey = shallowRef<ApiKey | null>(null)

function openBudgetReset(key: ApiKey) {
  resettingKey.value = key
  showBudgetResetModal.value = true
}
const {
  loading,
  apiKeys,
  loadApiKeys,
  searchQuery,
  sort,
  apiKeyPagination,
  handlePageChange,
  handlePageSizeChange,
  handleSortChange,
} = useApiKeysQuery()

const {
  groups,
  loading: loadingGroups,
  loadGroups,
} = useAccountGroupCatalog({ immediate: false })

const {
  showUseKeyModal,
  selectedUseKey,
  showCreatedKeyModal,
  createdKey,
  showImportKeyModal,
  selectedImportKey,
  revealingKeys,
  showCreatedKey,
  clearCreatedKey,
  copyToClipboard,
  copyApiKey,
  importCreatedKey,
  openUseKeyModal,
  openImportKeyModal,
  importSelectedKey,
} = useApiKeyUse()

const {
  showFormModal,
  showAllAccountsConfirm,
  editingKey,
  savingKey,
  form,
  openCreate,
  openEdit,
  clearCustomKey,
  requestSave,
  confirmAllAccountsScope,
} = useApiKeyEditor({ reload: loadApiKeys, onCreated: showCreatedKey })

const {
  showDeleteModal,
  showSingleDeleteModal,
  pendingDeleteKey,
  deleteCount,
  deletingKey,
  batchDeleting,
  updatingStatusKeyIds,
  requestDeleteKey,
  handleDelete,
  handleBatchDelete,
  handleToggleStatus,
} = useApiKeyMutations({ selectedIds, reload: loadApiKeys })

const { allSelected, indeterminate, selectedRowKeys, toggleSelection, toggleAll } = usePageSelection(
  apiKeys,
  selectedIds,
)

// 翻页后仍可批量编辑，保留每个勾选项最近一次载入的配置。
const selectedKeys = new Map<string, ApiKey>()
watch([selectedIds, apiKeys], ([ids, rows]) => {
  for (const id of selectedKeys.keys()) {
    if (!ids.has(id))
      selectedKeys.delete(id)
  }
  for (const row of rows) {
    if (ids.has(row.id))
      selectedKeys.set(row.id, row)
  }
}, { flush: 'sync' })

function editSelectedKeys() {
  const keys = [
    ...selectedKeys.values(),
  ]
  const [first] = keys
  if (keys.length === 1 && first) {
    openEdit(first)
  }
  else if (keys.length > 1) {
    batchKeys.value = keys
    showBatchEdit.value = true
  }
}

function finishBatchEdit(ids: string[]) {
  const remaining = new Set(selectedIds.value)
  for (const id of ids)
    remaining.delete(id)
  selectedIds.value = remaining
  void loadApiKeys()
}

watch([showFormModal, showBatchEdit], ([editor, batch]) => {
  if (editor || batch)
    void loadGroups()
})
</script>

<template>
  <div class="flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('navigation.apiKeys')"
      :description="t('keys.page.description')"
    />

    <ZCard
      class="mt-5 flex min-h-125 flex-1 basis-0 flex-col"
    >
      <template #header>
        <ApiKeyFilters
          v-model:search="searchQuery"
          :batch-deleting="batchDeleting"
          :selected-count="selectedIds.size"
          @create="openCreate"
          @edit-selected="editSelectedKeys"
          @delete-selected="showDeleteModal = true"
        />
      </template>

      <template #body>
        <div class="flex h-full min-h-0 flex-col">
          <ZTable
            class="min-h-0 flex-1"
            :columns="apiKeyColumns"
            :data="apiKeys"
            :loading="loading"
            :selected-row-keys="selectedRowKeys"
            :sort="sort"
            :empty-text="t('keys.page.noApiKeyYet')"
            @sort-change="handleSortChange"
          >
            <template #header-selection>
              <ZCheckbox
                :model-value="allSelected"
                :indeterminate="indeterminate"
                :aria-label="t('keys.page.selectCurrentPageKey')"
                @update:model-value="toggleAll"
              />
            </template>
            <template #selection="{ row }">
              <ZCheckbox
                :model-value="selectedIds.has(row.id)"
                :aria-label="t('keys.page.selectKey')"
                @update:model-value="toggleSelection(row.id)"
              />
            </template>
            <template #identity="{ row }">
              <div class="grid min-w-0 gap-1">
                <strong class="truncate text-z text-z-text">
                  {{ row.name }}
                </strong>
                <span v-if="row.label" class="truncate text-z-xs font-emphasis text-z-text-quaternary">
                  {{ row.label }}
                </span>
              </div>
            </template>
            <template #prefix="{ row }">
              <ApiKeyPrefixCell
                :prefix="row.prefix"
                :revealing="revealingKeys.has(row.id)"
                :copying="revealingKeys.get(row.id) === 'copy'"
                @copy="copyApiKey(row)"
              />
            </template>
            <template #scope="{ row }">
              <div class="grid w-full justify-items-center gap-1.5">
                <div v-if="row.routingScope === 'all'" class="flex items-center justify-center gap-2">
                  <span class="inline-flex h-6 items-center rounded-lg bg-z-warning-container px-2 text-z-xs font-bold text-z-warning-on-container">
                    {{ t('keys.fields.allAccounts') }}
                  </span>
                </div>
                <AccountGroupMarks v-else :groups="row.groups" />
              </div>
            </template>
            <template #budget="{ row }">
              <ApiKeyBudgetCell :api-key="row" />
            </template>
            <template #limits="{ row }">
              <dl class="m-0 grid grid-cols-[max-content_minmax(0,1fr)] gap-x-2 gap-y-1 text-xs tabular-nums">
                <dt class="text-right text-z-text-tertiary">
                  {{ t('keys.page.concurrency') }}
                </dt>
                <dd class="m-0 break-all whitespace-normal text-z-text">
                  {{ row.maxConcurrency || '∞' }}
                </dd>
                <dt class="text-right text-z-text-tertiary">
                  RPM
                </dt>
                <dd class="m-0 break-all whitespace-normal text-z-text">
                  {{ row.requestsPerMinute || '∞' }}
                </dd>
              </dl>
            </template>
            <template #enabled="{ row }">
              <ApiKeyStatusBadge :api-key="row" />
            </template>
            <template #lastUsedAt="{ row }">
              <LastUsedAtCell :value="row.lastUsedAt" />
            </template>
            <template #actions="{ row }">
              <ApiKeyActions
                :api-key="row"
                :deleting="deletingKey"
                :revealing="revealingKeys.has(row.id)"
                :configuring="revealingKeys.get(row.id) === 'use'"
                :updating-status="updatingStatusKeyIds.has(row.id)"
                @edit="openEdit"
                @statistics="statisticsKey = $event"
                @reset-budget="openBudgetReset"
                @delete="requestDeleteKey"
                @import-client="openImportKeyModal"
                @toggle="handleToggleStatus"
                @use="openUseKeyModal"
              />
            </template>
          </ZTable>
          <ZPagination
            v-bind="apiKeyPagination"
            :disabled="loading"
            @update:current-page="handlePageChange"
            @size-change="handlePageSizeChange"
          />
        </div>
      </template>
    </ZCard>

    <ApiKeyBatchEditModal
      v-model="showBatchEdit" :keys="batchKeys" :groups="groups" :group-loading="loadingGroups" @saved="finishBatchEdit"
    />
    <ApiKeyFormModal
      v-model="showFormModal"
      v-model:form="form"
      :groups="groups"
      :group-loading="loadingGroups"
      :editing="Boolean(editingKey)"
      :saving="savingKey"
      @save="requestSave"
      @closed="clearCustomKey"
    />

    <ApiKeyCreatedModal
      v-model="showCreatedKeyModal"
      :created-key="createdKey"
      @import-client="importCreatedKey"
      @closed="clearCreatedKey"
    />

    <ApiKeyStatisticsModal v-if="statisticsKey" :api-key="statisticsKey" @closed="statisticsKey = null" />

    <ApiKeyBudgetResetModal
      v-model="showBudgetResetModal"
      :api-key="resettingKey"
      @reset="loadApiKeys"
    />

    <ApiKeyConfigModal
      v-model="showUseKeyModal"
      :api-key="selectedUseKey"
      @copy="copyToClipboard"
      @closed="selectedUseKey = null"
    />

    <ClientImportModal
      v-model="showImportKeyModal"
      @select="importSelectedKey"
      @closed="selectedImportKey = null"
    />

    <ZConfirmDialog
      v-model="showAllAccountsConfirm"
      :title="t('keys.scope.allAccounts.title')"
      :description="t('keys.scope.allAccounts.description')"
      :confirm-text="t('keys.scope.allAccounts.confirm')"
      :loading="savingKey"
      @confirm="confirmAllAccountsScope"
    />

    <ZConfirmDialog
      v-model="showDeleteModal"
      :title="t('common.actions.delete')"
      :description="t('keys.page.batchDeleteWarning')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="batchDeleting"
      @confirm="handleBatchDelete"
    >
      <p class="m-0">
        {{ t('keys.page.batchDeleteDescription', { count: deleteCount }) }}
      </p>
    </ZConfirmDialog>

    <ZConfirmDialog
      v-model="showSingleDeleteModal"
      :title="t('keys.page.deleteApiKey')"
      :description="t('keys.page.deleteWarning')"
      destructive
      :confirm-text="t('common.actions.delete')"
      :loading="deletingKey"
      @confirm="handleDelete"
    >
      <p class="m-0">
        {{ t('keys.page.delete', { name: pendingDeleteKey?.name || pendingDeleteKey?.prefix || t('keys.page.apiKey') }) }}
      </p>
    </ZConfirmDialog>
  </div>
</template>
