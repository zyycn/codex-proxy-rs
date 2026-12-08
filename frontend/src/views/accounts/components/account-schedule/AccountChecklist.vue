<script setup lang="ts">
import type { SchedulePageLoader } from './model'
import { ZButton, ZCheckbox, ZInput, ZPagination, ZScrollbar, ZSegmented, ZSkeleton } from '@codex-proxy/ui'
import { Search } from '@lucide/vue'
import { computed, ref, watch } from 'vue'
import AccountPlanBadge from '@/components/account-plan-badge/index.vue'
import { usePageSelection } from '@/composables/usePageSelection'
import { t } from '@/i18n'
import { useAccountPages } from './useAccountPages'

const props = defineProps<{ loadPage: SchedulePageLoader, memberIds: ReadonlySet<string> }>()
const selected = defineModel<string[]>({ required: true })
const kind = ref<'account' | 'group'>('account')
const options = [
  {
    value: 'account',
    label: t('accounts.schedule.account'),
  },
  {
    value: 'group',
    label: t('accounts.schedule.group'),
  },
]
const { search, page, pageSize, items: pageRows, total, loading, error, execute } = useAccountPages(props.loadPage, () => kind.value, 10)
watch(kind, () => {
  search.value = ''
})
const checkedIds = computed({
  get: () => new Set(selected.value),
  set: (ids: Set<string>) => { selected.value = [...ids] },
})
const { allSelected, indeterminate, toggleSelection, toggleAll } = usePageSelection(pageRows, checkedIds)
</script>

<template>
  <div class="grid w-full min-w-0 gap-2">
    <div class="flex flex-wrap items-center gap-2">
      <ZSegmented v-model="kind" :options="options" size="small" :aria-label="t('accounts.schedule.targetType')" />
      <ZInput v-model="search" size="small" clearable class="min-w-28 flex-1" :aria-label="kind === 'group' ? t('accounts.schedule.findGroup') : t('accounts.schedule.findAccount')" :placeholder="kind === 'group' ? t('accounts.schedule.searchGroup') : t('accounts.schedule.search')">
        <template #prefix>
          <Search :size="14" />
        </template>
      </ZInput>
    </div>
    <div class="flex items-center justify-between rounded-z-sm bg-z-fill-quaternary px-2 py-1.5 text-z-xs text-z-text-secondary">
      <ZCheckbox
        :label="t('accounts.schedule.selectPage')" :disabled="loading || !!error || !pageRows.length" :model-value="allSelected"
        :indeterminate="indeterminate" @update:model-value="toggleAll()"
      />
      <span>{{ total }} {{ kind === 'group' ? t('accounts.schedule.groupsUnit') : t('accounts.schedule.accountsUnit') }}</span>
    </div>
    <ZScrollbar :key="`${kind}:${page}:${search}`" class="[--picker-height:min(28dvh,13rem)] @min-[42rem]/editor:[--picker-height:min(40dvh,21rem)]" height="var(--picker-height)">
      <div v-if="loading" class="grid gap-3 p-2" role="status" :aria-label="t('common.status.loading')">
        <ZSkeleton v-for="i in 4" :key="i" class="h-6 w-3/4" />
      </div>
      <div v-else-if="error" class="grid justify-items-center gap-2 p-3 text-z-xs">
        {{ error }}<ZButton size="small" @click="execute()">
          {{ t('common.actions.refresh') }}
        </ZButton>
      </div>
      <template v-else>
        <ZCheckbox
          v-for="account in pageRows" :key="account.id" class="grid! min-h-9 w-full grid-cols-[auto_minmax(0,1fr)] rounded-z-sm py-1.5 pr-3 pl-2 hover:bg-z-fill-quaternary"
          :model-value="checkedIds.has(account.id)" :label="account.name" @update:model-value="toggleSelection(account.id)"
        >
          <template #label>
            <span class="flex items-center gap-2">
              <span class="min-w-0 flex-1">
                <span class="block text-z-sm leading-snug wrap-anywhere">{{ account.name }}</span>
                <span v-if="account.subscription" class="mt-0.5 flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
                  <span v-if="account.group" class="min-w-0 text-z-xs leading-tight font-normal wrap-anywhere text-z-text-secondary">{{ account.group }}</span>
                  <AccountPlanBadge size="xs" class="h-3.5! px-1! text-[9px]!" v-bind="account.subscription" :plan-type-display="account.subscription.planTypeDisplay ?? t('accounts.schedule.unknownPlan')" />
                </span>
              </span>
              <span v-if="memberIds.has(account.id)" class="shrink-0 text-z-xs font-normal text-z-text-secondary">{{ t('accounts.schedule.enrolled') }}</span>
            </span>
          </template>
        </ZCheckbox>
        <p v-if="!pageRows.length" class="m-0 py-3 text-center text-z-sm text-z-text-secondary">
          {{ kind === 'group' ? t('accounts.schedule.noGroupMatch') : t('accounts.schedule.noAccountMatch') }}
        </p>
      </template>
    </ZScrollbar>
    <ZPagination v-if="total > 10" :current-page="page" :page-size="pageSize" class="mt-0!" :page-sizes="[10, 20, 50]" :total="total" @current-change="execute({ page: $event })" @size-change="execute({ page: 1, pageSize: $event })" />
  </div>
</template>
