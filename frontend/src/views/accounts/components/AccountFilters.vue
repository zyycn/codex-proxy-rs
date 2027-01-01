<script setup lang="ts">
import type { AccountGroupRef } from '@/api'

import { ZButton, ZInput, ZMenuItem, ZSelect } from '@codex-proxy/ui'
import { Download, ListTodo, Pencil, Power, PowerOff, Search, Trash2, Upload } from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { MAX_ACCOUNT_BATCH_UPDATE } from '@/api'
import BatchActionMenu from '@/components/BatchActionMenu.vue'
import ProviderFilter from '@/components/ProviderFilter.vue'
import { accountStatusFilterOptions } from '../constants'
import AccountActionMenuItem from './AccountActionMenuItem.vue'

const props = defineProps<{
  hasImportTasks: boolean
  activeImportCount: number
  selectedCount: number
  schedulingSelected: boolean
  schedulingDisabledReason?: string
  batchDeleting: boolean
  exportingAccounts: boolean
  exportDisabledReason: string
  groups: AccountGroupRef[]
  groupsLoading: boolean
}>()

const emit = defineEmits<{
  deleteSelected: []
  exportSelected: []
  importTasks: []
  create: []
  editSelected: []
  setSelectedScheduling: [enabled: boolean]
}>()

const { t } = useI18n({ useScope: 'global' })
const exceedsUpdateLimit = computed(() => props.selectedCount > MAX_ACCOUNT_BATCH_UPDATE)
const updateLimitReason = computed(() => exceedsUpdateLimit.value
  ? t('accounts.actions.batchUpdateLimit', { count: MAX_ACCOUNT_BATCH_UPDATE })
  : undefined)
const schedulingReason = computed(() => updateLimitReason.value ?? props.schedulingDisabledReason)

const search = defineModel<string>('search', { required: true })
const status = defineModel<string>('status', { required: true })
const provider = defineModel<string>('provider', { required: true })
const group = defineModel<string>('group', { required: true })
const groupOptions = computed(() => [
  {
    label: t('accounts.filters.allGroups'),
    value: '',
  },
  {
    label: t('accounts.filters.ungroupedAccounts'),
    value: 'ungrouped',
  },
  ...props.groups.map(group => ({
    label: group.enabled
      ? group.name
      : t('accounts.filters.disabled', { name: group.name }),
    value: group.id,
  })),
])
</script>

<template>
  <div
    class="flex w-full flex-col gap-3 wide-page:flex-row wide-page:flex-wrap wide-page:items-center"
    role="group"
    :aria-label="t('accounts.filters.label')"
  >
    <div
      class="grid w-full min-w-0 grid-cols-1 items-center gap-2 @min-[21rem]/page:grid-cols-2 @xl/page:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_10.25rem] wide-page:flex wide-page:max-w-210 wide-page:flex-[1_1_42.5rem] wide-page:gap-3"
    >
      <ZInput
        v-model="search"
        :aria-label="t('accounts.filters.searchLabel')"
        :placeholder="t('accounts.filters.searchLabel')"
        class="col-span-full min-w-0 wide-page:flex-1"
      >
        <template #prefix>
          <Search class="size-4.5 text-z-text-tertiary" />
        </template>
      </ZInput>

      <ZSelect
        v-model="status"
        :options="accountStatusFilterOptions"
        :aria-label="t('accounts.filters.statusLabel')"
        class="w-full min-w-0 wide-page:w-40 wide-page:shrink-0"
      />

      <ZSelect
        v-model="group"
        :options="groupOptions"
        :disabled="groupsLoading"
        :aria-label="t('accounts.filters.groupLabel')"
        class="w-full min-w-0 wide-page:w-40 wide-page:shrink-0"
      />

      <ProviderFilter
        v-model="provider"
        class="col-span-full w-full @xl/page:col-span-1 wide-page:w-auto wide-page:shrink-0"
      />
    </div>

    <div
      class="flex w-full min-w-0 flex-wrap items-center justify-end gap-2 wide-page:ml-auto wide-page:w-auto wide-page:shrink-0 wide-page:self-end"
    >
      <BatchActionMenu :count="selectedCount">
        <p v-if="updateLimitReason" role="note" class="m-0 max-w-56 px-3 py-2 text-z-xs text-z-text-secondary">
          {{ updateLimitReason }}
        </p>
        <ZMenuItem :disabled="exceedsUpdateLimit" :aria-description="updateLimitReason" @click="emit('editSelected')">
          <template #icon>
            <Pencil class="size-3.5 text-z-text-quaternary" />
          </template>
          {{ t('common.batch.edit') }}
        </ZMenuItem>
        <AccountActionMenuItem :disabled="schedulingSelected" :disabled-reason="schedulingReason" @click="emit('setSelectedScheduling', true)">
          <template #icon>
            <Power class="size-3.5" :class="!schedulingSelected && !schedulingReason && 'text-z-success'" />
          </template>
          {{ t('accounts.actions.enableScheduling') }}
        </AccountActionMenuItem>
        <AccountActionMenuItem :disabled="schedulingSelected" :disabled-reason="schedulingReason" @click="emit('setSelectedScheduling', false)">
          <template #icon>
            <PowerOff class="size-3.5" :class="!schedulingSelected && !schedulingReason && 'text-z-warning'" />
          </template>
          {{ t('accounts.actions.disableScheduling') }}
        </AccountActionMenuItem>
        <ZMenuItem
          :loading="exportingAccounts"
          :disabled="Boolean(exportDisabledReason)"
          :aria-description="exportDisabledReason || undefined"
          @click="emit('exportSelected')"
        >
          <template #icon>
            <Download class="size-3.5 text-z-text-quaternary" />
          </template>
          {{ t('accounts.actions.export') }}
        </ZMenuItem>
        <ZMenuItem type="danger" :disabled="schedulingSelected" :loading="batchDeleting" @click="emit('deleteSelected')">
          <template #icon>
            <Trash2 class="size-3.5" />
          </template>
          {{ t('common.batch.delete') }}
        </ZMenuItem>
      </BatchActionMenu>
      <ZButton v-if="hasImportTasks" class="whitespace-nowrap" @click="emit('importTasks')">
        <ListTodo class="size-4" />
        {{ t('accounts.filters.importTasks') }} <span v-if="activeImportCount" class="font-mono text-z-link">{{ activeImportCount }}</span>
      </ZButton>
      <slot name="actions" />
      <ZButton type="primary" class="whitespace-nowrap" @click="emit('create')">
        <Upload class="size-4" />
        {{ t('accounts.filters.importAccount') }}
      </ZButton>
    </div>
  </div>
</template>
