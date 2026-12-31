<script setup lang="ts">
import type { PluginCatalogItem, PluginCatalogStatus } from '@/api'

import { defineTableColumns, ZButton, ZCard, ZEmpty, ZIconButton, ZInput, ZPagination, ZScrollbar, ZSegmented, ZSelect, ZTable, ZTag } from '@codex-proxy/ui'
import { LayoutGrid, List, Puzzle, Search, Settings2 } from '@lucide/vue'
import { computed, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { actionColumn } from '@/utils/table'
import { PLUGIN_STATUS_LABELS } from '../constants'
import { pluginStatusType } from '../utils/catalog'
import PluginCapabilityTags from './PluginCapabilityTags.vue'
import PluginIcon from './PluginIcon.vue'
import PluginStatusNotice from './PluginStatusNotice.vue'

const props = defineProps<{
  plugins: PluginCatalogItem[]
  loading: boolean
  loadingPluginId: string
  pagination: { currentPage: number, pageSize: number, total: number }
}>()

defineEmits<{
  manage: [id: string]
  changePage: [page: number]
  changeSize: [size: number]
}>()

const { t } = useI18n({ useScope: 'global' })

const search = defineModel<string>('search', { required: true })
const status = defineModel<PluginCatalogStatus | 'all'>('status', { required: true })
const display = shallowRef('cards')
const filtered = computed(() => Boolean(search.value.trim()) || status.value !== 'all')
const statusOptions = computed(() => ([
  {
    label: t('common.status.all'),
    value: 'all',
  },
  ...Object.entries(PLUGIN_STATUS_LABELS.value).map(([value, label]) => ({ value, label })),
]))
const displayOptions = computed(() => ([
  {
    label: t('plugins.catalog.cardView'),
    value: 'cards',
    icon: LayoutGrid,
  },
  {
    label: t('plugins.catalog.listView'),
    value: 'list',
    icon: List,
  },
]))
const rows = computed(() => props.plugins.map(plugin => ({
  ...plugin,
  failureReason: plugin.multipleEnabled
    ? t('plugins.configuration.legacy.multipleEnabledNotice')
    : undefined,
  versionTitle: `${plugin.current
    ? t('plugins.catalog.currentVersion')
    : t('plugins.catalog.installedVersion')}：${plugin.version}`,
})))
const columns = computed(() => (defineTableColumns<(typeof rows.value)[number]>([
  {
    key: 'plugin',
    label: t('navigation.plugins'),
    kind: 'identity',
    size: '3xl',
  },
  {
    key: 'status',
    label: t('common.fields.status'),
    kind: 'custom',
    size: 'lg',
  },
  {
    key: 'capabilities',
    label: t('plugins.catalog.provideFunctionality'),
    kind: 'custom',
    size: 'xl',
  },
  {
    key: 'configurations',
    label: t('plugins.catalog.versionCount'),
    kind: 'custom',
    size: 'lg',
  },
  actionColumn(1),
])))
</script>

<template>
  <div class="flex h-full min-h-0 flex-col gap-2">
    <div class="flex shrink-0 flex-wrap items-center gap-3 p-1">
      <ZInput v-model="search" :aria-label="t('plugins.catalog.searchForInstalledPlugins')" :placeholder="t('plugins.catalog.searchPluginsPublishers')" class="min-w-0 flex-1 basis-full sm:max-w-72 sm:basis-auto">
        <template #prefix>
          <Search class="size-4" />
        </template>
      </ZInput>
      <ZSelect v-model="status" :options="statusOptions" :aria-label="t('plugins.catalog.pluginStatus')" class="w-36" />
      <ZSegmented v-model="display" :options="displayOptions" :aria-label="t('plugins.catalog.pluginDisplayMode')" display="icon" class="ml-auto w-20 shrink-0" />
    </div>
    <ZEmpty v-if="loading && !plugins.length" :icon="Puzzle" :title="t('plugins.catalog.loading')" surface="none" class="flex-1 content-center" role="status" aria-busy="true" />
    <ZEmpty v-else-if="!plugins.length" :icon="Puzzle" :title="filtered ? t('plugins.catalog.noMatchingPlugins') : t('plugins.catalog.installYourFirstPlugin')" :description="filtered ? t('plugins.catalog.tryAnotherNameOrStatus') : t('plugins.catalog.emptyDescription')" surface="none" class="flex-1 content-center">
      <template v-if="filtered" #action>
        <ZButton @click="search = ''; status = 'all'">
          {{ t('plugins.catalog.clearFilters') }}
        </ZButton>
      </template>
    </ZEmpty>
    <ZScrollbar v-else-if="display === 'cards'" class="min-h-0 flex-1" :aria-busy="loading">
      <ul class="m-0 grid list-none grid-cols-[repeat(auto-fill,minmax(min(100%,30rem),1fr))] items-start gap-4 p-1" :aria-label="t('plugins.catalog.pluginInstalled')">
        <li v-for="plugin in rows" :key="plugin.pluginId">
          <ZCard padding="compact">
            <div class="flex min-w-0 items-start gap-3">
              <PluginIcon :metadata="plugin" class="size-10 shrink-0 rounded-z" />
              <div class="grid min-w-0 flex-1 gap-1">
                <div class="flex min-w-0 items-center gap-2">
                  <strong class="truncate text-z-sm">{{ plugin.displayName }}</strong>
                  <ZTag size="small" class="shrink-0" :aria-label="plugin.versionTitle">
                    <span class="block max-w-28 truncate">{{ plugin.version }}</span>
                  </ZTag>
                </div>
                <span class="truncate text-z-xs text-z-text-secondary">{{ plugin.publisher }}</span>
              </div>
              <PluginStatusNotice v-if="plugin.current" :instance="plugin.current" :failure-reason="plugin.failureReason" />
              <ZTag v-if="!['failed', 'incompatible'].includes(plugin.status)" :type="pluginStatusType(plugin.status)" size="small">
                {{ PLUGIN_STATUS_LABELS[plugin.status] }}
              </ZTag>
            </div>
            <p class="my-4 line-clamp-2 min-h-10 text-z-sm leading-relaxed text-z-text-secondary">
              {{ plugin.description || t('plugins.catalog.noDescription') }}
            </p>
            <PluginCapabilityTags :metadata="plugin" />
            <div class="mt-5 flex flex-wrap items-center justify-between gap-3">
              <span class="text-z-xs text-z-text-secondary">{{ t('plugins.catalog.versions', { count: plugin.versionCount }) }}</span>
              <ZIconButton class="ml-auto" :loading="loadingPluginId === plugin.pluginId" :aria-label="t('plugins.catalog.manage', { displayName: plugin.displayName })" size="small" @click="$emit('manage', plugin.pluginId)">
                <Settings2 class="size-4" />
              </ZIconButton>
            </div>
          </ZCard>
        </li>
      </ul>
    </ZScrollbar>
    <ZTable v-else class="min-h-0 flex-1" :columns="columns" :data="rows" :row-key="row => row.pluginId" :aria-busy="loading">
      <template #plugin="{ row }">
        <div class="flex min-w-0 items-center gap-3">
          <PluginIcon :metadata="row" class="size-9 rounded-z" />
          <div class="grid min-w-0 gap-1">
            <div class="flex min-w-0 items-center gap-2">
              <strong class="truncate">{{ row.displayName }}</strong>
              <ZTag size="small" class="shrink-0" :aria-label="row.versionTitle">
                <span class="block max-w-28 truncate">{{ row.version }}</span>
              </ZTag>
            </div>
            <span class="truncate text-z-xs text-z-text-secondary">{{ row.publisher }}</span>
          </div>
        </div>
      </template>
      <template #status="{ row }">
        <div class="flex items-center gap-1.5">
          <PluginStatusNotice v-if="row.current" :instance="row.current" :failure-reason="row.failureReason" />
          <ZTag v-if="!['failed', 'incompatible'].includes(row.status)" :type="pluginStatusType(row.status)">
            {{ PLUGIN_STATUS_LABELS[row.status] }}
          </ZTag>
        </div>
      </template>
      <template #capabilities="{ row }">
        <PluginCapabilityTags :metadata="row" />
      </template>
      <template #configurations="{ row }">
        {{ t('plugins.catalog.versions', { count: row.versionCount }) }}
      </template>
      <template #actions="{ row }">
        <ZIconButton size="small" :loading="loadingPluginId === row.pluginId" :aria-label="t('plugins.catalog.manage', { displayName: row.displayName })" @click="$emit('manage', row.pluginId)">
          <Settings2 class="size-4" />
        </ZIconButton>
      </template>
    </ZTable>
    <ZPagination v-if="pagination.total > 0" v-bind="pagination" :disabled="loading" @current-change="$emit('changePage', $event)" @size-change="$emit('changeSize', $event)" />
  </div>
</template>
