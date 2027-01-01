<script setup lang="ts">
import type { TableInstance } from '@codex-proxy/ui'
import type { TargetTestProxy } from './composables/useProxyTargetTest'
import type { OutboundProxyRecord } from '@/api'

import { ZButton, ZCard, ZConfirmDialog, ZInput, ZMenuItem, ZPageHeader, ZPagination, ZRadio, ZRadioGroup, ZTable, ZTag } from '@codex-proxy/ui'
import { LockKeyhole, Plus, Search, Trash2, Users, Wifi } from '@lucide/vue'
import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import BatchActionMenu from '@/components/BatchActionMenu.vue'
import DisabledProxyPopover from '@/components/DisabledProxyPopover.vue'
import HelpPopover from '@/components/HelpPopover.vue'
import { useTableSelection } from '@/composables/useTableSelection'
import ProxyAccountsModal from './components/proxy-accounts-modal/index.vue'
import ProxyFormModal from './components/proxy-form-modal/index.vue'
import ProxyActions from './components/ProxyActions.vue'
import ProxyRegion from './components/ProxyRegion.vue'
import ProxyTargetDialog from './components/ProxyTargetDialog.vue'
import { useProxies } from './composables/useProxies'
import { useProxyBatchTesting } from './composables/useProxyBatchTesting'
import { useProxyDeletion } from './composables/useProxyDeletion'
import { useProxyColumns } from './constants'

const { t } = useI18n({ useScope: 'global' })

const {
  search,
  proxies,
  loading,
  pagination,
  loadProxies,
  reloadAfterCreate,
  showForm,
  editing,
  form,
  formTestResult,
  saving,
  testingIds,
  updatingIds,
  showDisable,
  pendingDisable,
  disabledPolicy,
  disabling,
  toggleEnabled,
  confirmDisable,
  testingConnection,
  detectingLocation,
  openForm,
  checkProxy,
  testSavedProxies,
  testConnection,
  detectLocation,
  save,
  setPage,
  setPageSize,
  clearCredentials,
} = useProxies()
const showAccounts = shallowRef(false)
const inspected = shallowRef<OutboundProxyRecord | null>(null)
const { selectedIds, selectedRowKeys } = useTableSelection()
const table = useTemplateRef<TableInstance<OutboundProxyRecord>>('table')
const selectedRows = () => table.value?.getSelectionRows() ?? []
const { busy: batchTesting, start: testSelectedProxies } = useProxyBatchTesting({
  selectedIds,
  selectedRows,
  test: testSavedProxies,
  reload: () => loadProxies({ silent: true }),
})
const { showDelete, pendingDelete, linkedAccounts, deleting, requestDelete, confirmDelete } = useProxyDeletion({
  selectedIds,
  selectedRows,
  reload: () => loadProxies({ silent: true }),
})
const batchBusy = computed(() => batchTesting.value || deleting.value)
const batchDisabled = computed(() => loading.value || batchBusy.value
  || selectedRowKeys.value.some(id => testingIds.value.has(id) || updatingIds.value.has(id)))
const proxyColumns = useProxyColumns(() => batchBusy.value)

const targetTest = shallowRef<{ proxy: OutboundProxyRecord, selectedProxies: TargetTestProxy[] }>()

function openTargetTest(proxy: OutboundProxyRecord) {
  const byId = new Map(selectedRows().map(row => [row.id, row]))
  const selectedProxies = selectedIds.value.has(proxy.id) && selectedIds.value.size > 1
    ? selectedRowKeys.value.map(id => byId.get(id) ?? { id, name: id })
    : []
  targetTest.value = { proxy, selectedProxies }
}

watch(search, () => {
  selectedIds.value = new Set()
})
</script>

<template>
  <div class="flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('navigation.proxies')"
      :description="t('proxies.page.description')"
    />
    <ZCard class="mt-5 flex min-h-125 flex-1 basis-0 flex-col">
      <template #header>
        <div class="flex w-full flex-col gap-3 sm:flex-row sm:items-center">
          <ZInput v-model="search" :disabled="batchBusy" class="sm:w-80" :aria-label="t('proxies.page.searchLabel')" :placeholder="t('proxies.page.searchPlaceholder')">
            <template #prefix>
              <Search class="size-4.5 text-z-text-tertiary" />
            </template>
          </ZInput>
          <div class="flex shrink-0 flex-wrap items-center justify-end gap-2 sm:ml-auto">
            <BatchActionMenu :count="selectedIds.size">
              <ZMenuItem :disabled="batchDisabled" :loading="batchTesting" @click="testSelectedProxies()">
                <template #icon>
                  <Wifi class="size-3.5 text-z-text-quaternary" />
                </template>
                {{ t('proxies.page.batchTest') }}
              </ZMenuItem>
              <ZMenuItem type="danger" :disabled="batchDisabled" @click="requestDelete()">
                <template #icon>
                  <Trash2 class="size-3.5" />
                </template>
                {{ t('common.batch.delete') }}
              </ZMenuItem>
            </BatchActionMenu>
            <ZButton type="primary" @click="openForm()">
              <template #icon>
                <Plus class="size-4" />
              </template>
              {{ t('proxies.editor.createTitle') }}
            </ZButton>
          </div>
        </div>
      </template>
      <template #body>
        <div class="flex h-full min-h-0 flex-col">
          <ZTable ref="table" v-model:selected-row-keys="selectedRowKeys" class="min-h-0 flex-1" :columns="proxyColumns" :data="proxies" :loading="loading" :empty-text="search.trim() ? t('proxies.page.noMatches') : t('proxies.page.empty')">
            <template #name="{ row }">
              <strong class="block truncate text-z text-z-text">{{ row.name }}</strong>
            </template>
            <template #address="{ row }">
              <span class="flex min-w-0 items-center gap-1 text-z-xs font-emphasis text-z-text-quaternary">
                <LockKeyhole v-if="row.hasAuthentication" class="size-3 shrink-0" :aria-label="t('proxies.page.credentialsSaved')" />
                <span class="truncate font-mono">{{ row.endpoint }}</span>
              </span>
            </template>
            <template #status="{ row }">
              <ZTag v-if="row.enabled" type="success">
                {{ t('common.status.enabled') }}
              </ZTag>
              <DisabledProxyPopover v-else variant="tag" :name="row.name" :requests-blocked="row.disabledPolicy === 'pause_accounts'" />
            </template>
            <template #exitIp="{ row }">
              <div v-if="row.lastTest?.exitIpv4 && row.lastTest?.exitIpv6" class="flex flex-col gap-0.5 font-mono text-z-xs">
                <span class="truncate">
                  {{ row.lastTest.exitIpv4 }}
                </span>
                <span class="truncate">
                  {{ row.lastTest.exitIpv6 }}
                </span>
              </div>
              <div v-else-if="row.lastTest?.exitIpv4" class="truncate font-mono text-z-xs">
                {{ row.lastTest.exitIpv4 }}
              </div>
              <div v-else-if="row.lastTest?.exitIpv6" class="truncate font-mono text-z-xs">
                {{ row.lastTest.exitIpv6 }}
              </div>
              <span v-else-if="row.lastTest?.exitIp" class="block truncate font-mono text-z-xs">{{ row.lastTest.exitIp }}</span>
              <span v-else class="text-z-text-quaternary">-</span>
            </template>
            <template #region="{ row }">
              <ProxyRegion :proxy="row" class="text-z-sm" />
            </template>
            <template #latency="{ row }">
              <span v-if="testingIds.has(row.id)" class="text-z-text-secondary">{{ t('proxies.page.underTest') }}</span>
              <span v-else-if="row.lastTest?.success" class="whitespace-nowrap tabular-nums text-z-success">
                {{ row.lastTest.latencyMs }} ms
              </span>
              <span v-else-if="row.lastTest" class="text-z-error">{{ t('common.status.failed') }}</span>
              <span v-else class="text-z-text-quaternary">{{ t('proxies.page.notTested') }}</span>
            </template>
            <template #accounts="{ row }">
              <ZButton link size="small" :icon="Users" class="w-fit text-z-sm! font-normal! hover:text-z-primary-text!" :aria-label="t('proxies.page.viewAccountsAssociatedWith', { name: row.name, count: row.accountCount })" @click="inspected = row; showAccounts = true">
                <span class="font-mono tabular-nums">{{ row.accountCount }}</span>
              </ZButton>
            </template>
            <template #testedAt="{ row }">
              {{ row.lastTestAtDisplay ?? '-' }}
            </template>
            <template #actions="{ row }">
              <ProxyActions
                :proxy="row"
                :testing="testingIds.has(row.id)"
                :batch-testing="batchTesting"
                :updating="updatingIds.has(row.id)"
                :dialog-active="(showForm && editing?.id === row.id) || (showDisable && pendingDisable?.id === row.id)"
                @test-target="openTargetTest(row)"
                @test="checkProxy"
                @edit="openForm"
                @toggle="toggleEnabled"
                @delete="requestDelete"
              />
            </template>
          </ZTable>
          <ZPagination v-bind="pagination" :disabled="loading" @current-change="setPage" @size-change="setPageSize" />
        </div>
      </template>
    </ZCard>

    <ProxyTargetDialog v-if="targetTest" v-bind="targetTest" @closed="targetTest = undefined" />
    <ProxyFormModal
      v-model="showForm"
      v-model:name="form.name"
      v-model:proxy-url="form.proxyUrl"
      v-model:max-websocket-connections="form.maxWebsocketConnections"
      v-model:custom-location="form.customLocation"
      v-model:location="form.location"
      :test-result="formTestResult"
      :proxy="editing"
      :saving="saving"
      :testing-connection="testingConnection"
      :detecting-location="detectingLocation"
      :test-saved-proxies="testSavedProxies"
      :reload-after-create="reloadAfterCreate"
      @save="save"
      @test="testConnection"
      @detect-location="detectLocation"
      @closed="clearCredentials"
    />
    <ZConfirmDialog
      v-model="showDisable"
      class="wrap-anywhere"
      :title="t('proxies.actions.disableProxy')"
      :description="pendingDisable ? t('proxies.policy.bindings', { name: pendingDisable.name, count: pendingDisable.accountCount }) : undefined"
      :confirm-text="t('proxies.actions.disableProxy')"
      :loading="disabling"
      @confirm="confirmDisable"
    >
      <ZRadioGroup v-model="disabledPolicy" class="flex-col items-stretch!" :aria-label="t('proxies.policy.label')" :disabled="disabling">
        <div class="flex items-center gap-1.5">
          <ZRadio value="deployment_default" :label="t('proxies.policy.useDefault')" />
          <HelpPopover
            compact placement="right" :label="t('common.form.fieldHelp', { label: t('proxies.policy.useDefault') })"
            :content="t('proxies.policy.defaultHelp')"
          />
        </div>
        <div class="flex items-center gap-1.5">
          <ZRadio value="pause_accounts" :label="t('proxies.policy.pauseAccounts')" />
          <HelpPopover compact placement="right-end" :label="t('common.form.fieldHelp', { label: t('proxies.policy.pauseAccounts') })">
            <div>{{ t('proxies.policy.pauseHelp') }}</div>
            <div>{{ t('proxies.policy.migrationHelp') }}</div>
          </HelpPopover>
        </div>
      </ZRadioGroup>
    </ZConfirmDialog>
    <ZConfirmDialog v-model="showDelete" :title="t('proxies.actions.deleteProxy')" :confirm-text="t('proxies.actions.deleteProxy')" destructive :loading="deleting" @confirm="confirmDelete">
      <p class="m-0 wrap-anywhere">
        {{ pendingDelete.length === 1 ? t('proxies.page.delete', { name: pendingDelete[0]?.name }) : t('proxies.page.deleteSelected', { count: pendingDelete.length }) }}
      </p>
      <p class="mt-3 mb-0 text-z-text-secondary">
        {{ t('proxies.page.deleteDescription', { count: linkedAccounts }) }}
      </p>
    </ZConfirmDialog>
    <ProxyAccountsModal v-model="showAccounts" :proxy="inspected" @changed="loadProxies({ silent: true })" />
  </div>
</template>
