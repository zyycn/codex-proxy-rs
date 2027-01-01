<script setup lang="ts">
import type { TableInstance } from '@codex-proxy/ui'
import type { TargetTestProxy } from './composables/useProxyTargetTest'
import type { OutboundProxyRecord } from '@/api'

import { ZButton, ZCard, ZConfirmDialog, ZInput, ZMenuItem, ZPageHeader, ZPagination, ZPopover, ZRadio, ZRadioGroup, ZTable, ZTag } from '@codex-proxy/ui'
import { LockKeyhole, Plus, Search, Trash2, Users, Wifi } from '@lucide/vue'
import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import BatchActionMenu from '@/components/BatchActionMenu.vue'
import { useTableSelection } from '@/composables/useTableSelection'
import ProxyAccountsModal from './components/proxy-accounts-modal/index.vue'
import ProxyFormModal from './components/proxy-form-modal/index.vue'
import ProxyActions from './components/ProxyActions.vue'
import ProxyDisablePolicy from './components/ProxyDisablePolicy.vue'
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
  blockFallbackWhenDisabled,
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
const { busy: batchTesting, start: testSelectedProxies } = useProxyBatchTesting({
  test: testSavedProxies,
  reload: () => loadProxies({ silent: true }),
})
const table = useTemplateRef<TableInstance<OutboundProxyRecord>>('table')
const { showDelete, pendingDelete, linkedAccounts, deleting, requestDelete, confirmDelete } = useProxyDeletion({
  selectedIds,
  selectedRows: () => table.value?.getSelectionRows() ?? [],
  reload: () => loadProxies({ silent: true }),
})
const batchBusy = computed(() => batchTesting.value || deleting.value)
const batchDisabled = computed(() => loading.value || batchBusy.value
  || selectedRowKeys.value.some(id => testingIds.value.has(id) || updatingIds.value.has(id)))
const proxyColumns = useProxyColumns(() => batchBusy.value)

const targetTest = shallowRef<{ proxy: OutboundProxyRecord, selectedProxies: TargetTestProxy[] }>()

function openTargetTest(proxy: OutboundProxyRecord) {
  const byId = new Map(proxies.value.map(row => [row.id, row]))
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
              <ZMenuItem :disabled="batchDisabled" :loading="batchTesting" @click="testSelectedProxies(selectedRowKeys)">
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
              <ZPopover v-else :trigger="['hover', 'click']" placement="top" role="tooltip">
                <template #reference="{ open, id }">
                  <button
                    type="button" class="inline-flex cursor-help rounded-z border-0 bg-transparent p-0 focus-visible:outline-2 focus-visible:outline-z-control-outline"
                    :aria-label="t('common.status.disabledName', { name: row.name })" :aria-expanded="open" :aria-describedby="open ? id : undefined"
                  >
                    <ZTag>{{ t('common.status.disabled') }}</ZTag>
                  </button>
                </template>
                <div class="max-w-[min(20rem,calc(100vw-2rem))] px-3 py-2 text-z">
                  <ProxyDisablePolicy :blocked="row.blockFallbackWhenDisabled" />
                </div>
              </ZPopover>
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
      v-model="showDisable" class="wrap-anywhere"
      :title="t('proxies.page.disable', { name: pendingDisable?.name })"
      :confirm-text="t('proxies.actions.disableProxy')" :loading="disabling" @confirm="confirmDisable"
    >
      <p class="m-0 mb-4 text-z-text-secondary">
        {{ t('proxies.page.boundAccounts', { count: pendingDisable?.accountCount }) }}
      </p>
      <ZRadioGroup v-model="blockFallbackWhenDisabled" :disabled="disabling" :aria-label="t('proxies.page.disablePolicy')" class="grid! w-full gap-y-1!">
        <ZRadio
          v-for="blocked in [false, true]" :key="String(blocked)" :value="blocked"
          class="w-full items-start! rounded-z px-3 py-2.5 [&_.z-radio\_\_indicator]:mt-[calc(0.5lh-0.5rem)]"
          :class="blockFallbackWhenDisabled === blocked ? 'bg-z-option-card-selected text-z-primary-text' : 'text-z-text hover:bg-z-option-card-hover'"
        >
          <ProxyDisablePolicy :blocked="blocked" />
        </ZRadio>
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
