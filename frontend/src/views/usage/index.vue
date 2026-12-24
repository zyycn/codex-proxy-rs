<script setup lang="ts">
import type { UsageErrorOrigin, UsageRecordStatus } from '@/api'
import { ZCard, ZDatePicker, ZIconButton, ZPageHeader, ZPagination, ZSelect, ZTableColumnSettings } from '@codex-proxy/ui'
import { Eye } from '@lucide/vue'
import { useElementSize } from '@vueuse/core'

import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import IconHintPopover from '@/components/IconHintPopover.vue'
import ProviderFilter from '@/components/ProviderFilter.vue'
import UsageRecordsTable from '@/components/usage-records-table/index.vue'
import UsageRecordStatusFilter from '@/components/UsageRecordStatusFilter.vue'
import UsageDetailModal from './components/UsageDetailModal.vue'
import UsageFilters from './components/UsageFilters.vue'
import UsageInsightsGrid from './components/UsageInsightsGrid.vue'
import UsageSummaryCards from './components/UsageSummaryCards.vue'
import { useUsageRecordColumns } from './composables/useUsageRecordColumns'
import { useUsageRecordsTable } from './composables/useUsageRecordsTable'
import { useUsageTimeRange } from './composables/useUsageTimeRange'
import { isErrorUsageRecord } from './utils/detail'

const { t } = useI18n({ useScope: 'global' })

const recordView = shallowRef<UsageRecordStatus>('success')
const errorOrigin = shallowRef<UsageErrorOrigin | 'all'>('all')
const sourceOptions = computed(() => [
  {
    value: 'all',
    label: t('usage.filters.allSources'),
  },
  ...([
    'upstream',
    'proxy',
    'connection',
    'unknown',
  ] as const)
    .map(value => ({
      value,
      label: t(`usage.error.origin.${value}`),
    })),
])
const { width: pageWidth } = useElementSize(useTemplateRef<HTMLElement>('usagePage'))
const { width } = useElementSize(useTemplateRef<HTMLElement>('tableArea'))
const columns = useUsageRecordColumns(recordView, width)
watch(recordView, () => {
  errorOrigin.value = 'all'
}, { flush: 'sync' })

const {
  timeRange,
  timeRangeParams,
  disabledDate,
  handleCalendarChange,
  handlePickerVisibility,
  refreshTimeRangeEnd,
  latestTimeRangeParams,
} = useUsageTimeRange()

const {
  filterField,
  filterValue,
  providerQuery,
  usagePagination,
  loading,
  records,
  summary,
  health,
  performance,
  cost,
  diagnostics,
  performanceMetric,
  costMetric,
  refreshingList,
  diagnosticDimension,
  loadUsageRecords,
  refreshUsageRecords,
  handlePageChange,
  handlePageSizeChange,
} = useUsageRecordsTable({
  timeRangeParams,
  latestTimeRangeParams,
  status: recordView,
  errorOrigin,
})

// 表格加载时保留上一页的行，列布局也随查询结果一起切换，避免表格先收起再撑开。
const tableColumns = computed<typeof columns.value>((previous) => {
  if (loading.value && previous)
    return previous
  return columns.value
})

const detailModal = useTemplateRef('detailModal')

watch(timeRange, () => {
  refreshTimeRangeEnd()
  void loadUsageRecords()
})
</script>

<template>
  <div ref="usagePage" class="@container/page w-full">
    <ZPageHeader class="justify-end" :title="t('navigation.usage')" :description="t('usage.page.description')">
      <template #actions>
        <div class="flex w-[100cqw] items-center justify-end gap-2 @md/page:w-auto">
          <ZDatePicker
            v-model="timeRange"
            type="daterange"
            :clearable="false"
            :editable="false"
            :disabled-date="disabledDate"
            single-panel
            :aria-label="t('usage.page.dateRangeLabel')"
            class="min-w-0 flex-1 @md/page:w-60 @md/page:flex-none @max-xs/page:[&>div]:gap-1 @max-xs/page:[&>div]:px-2"
            @calendar-change="handleCalendarChange"
            @visible-change="handlePickerVisibility"
          />
          <ProviderFilter
            v-model="providerQuery"
            :disabled="refreshingList"
            :compact="pageWidth < 400"
            class="shrink-0"
          />
        </div>
      </template>
    </ZPageHeader>

    <UsageSummaryCards :summary="summary.data" :error="summary.error" />
    <UsageInsightsGrid
      v-model:diagnostic-dimension="diagnosticDimension"
      v-model:performance-metric="performanceMetric"
      v-model:cost-metric="costMetric"
      :health="health"
      :performance="performance"
      :cost="cost"
      :diagnostics="diagnostics"
    />

    <ZCard
      class="mt-4 flex flex-col"
    >
      <template #header>
        <div>
          <h2 class="m-0 text-xl leading-[1.15] font-heavy text-z-text">
            {{ t('usage.page.requestDetails') }}
          </h2>
          <p
            class="mt-1.75 mb-0 text-z leading-[1.15] font-emphasis text-z-text-secondary"
          >
            {{ t('usage.page.recordsDescription') }}
          </p>
        </div>
      </template>

      <template #body>
        <div
          class="grid min-h-130 min-w-0 flex-1 grid-rows-[auto_minmax(0,1fr)] gap-3"
        >
          <UsageFilters
            v-model:field="filterField"
            v-model:value="filterValue"
            :loading="loading"
            :refreshing="refreshingList"
            @refresh="refreshUsageRecords"
          >
            <template #actions>
              <ZSelect
                v-if="recordView === 'error'"
                v-model="errorOrigin"
                :options="sourceOptions"
                :aria-label="t('usage.filters.errorSource')"
                class="w-38"
              />
              <UsageRecordStatusFilter v-model="recordView" show-labels />
              <ZTableColumnSettings
                :options="tableColumns.columnOptions.value"
                @change="tableColumns.setColumnVisible"
                @reorder="tableColumns.setColumnOrder"
                @reset="tableColumns.resetColumns"
              />
            </template>
          </UsageFilters>

          <div ref="tableArea" class="flex min-h-0 min-w-0 flex-col">
            <UsageRecordsTable
              :key="tableColumns.layoutKey"
              class="min-h-0 flex-1"
              :columns="tableColumns.visibleColumns.value"
              :rows="records"
              :show-account-avatar="false"
              :loading="loading"
              :empty-text="t('usage.page.noRequestsMatchTheseFilters')"
            >
              <template #actions="{ row }">
                <div class="table-actions">
                  <IconHintPopover :label="isErrorUsageRecord(row) ? t('usage.page.viewErrorDetails') : t('usage.page.viewUsageRecordDetails')">
                    <template #reference="{ label }">
                      <ZIconButton
                        text
                        size="small"
                        :aria-label="label"
                        @click="detailModal?.open(row)"
                      >
                        <Eye class="size-3.5" />
                      </ZIconButton>
                    </template>
                  </IconHintPopover>
                </div>
              </template>
            </UsageRecordsTable>
            <ZPagination
              v-bind="usagePagination"
              :disabled="loading"
              @update:current-page="handlePageChange"
              @size-change="handlePageSizeChange"
            />
          </div>
        </div>
      </template>
    </ZCard>

    <UsageDetailModal ref="detailModal" />
  </div>
</template>
