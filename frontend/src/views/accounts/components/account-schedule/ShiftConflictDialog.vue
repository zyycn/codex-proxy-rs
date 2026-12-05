<script setup lang="ts">
import type { ShiftConflict } from './intervals'
import type { Shift } from './model'
import { ZConfirmDialog, ZPagination } from '@codex-proxy/ui'
import { computed, ref } from 'vue'
import { t } from '@/i18n'
import { intervalLabel } from './intervals'

const props = defineProps<{ conflicts: ShiftConflict[], incoming: Shift[], names?: ReadonlyMap<string, string> }>()
const emit = defineEmits<{ close: [], confirm: [] }>()
const page = ref(1)
const size = ref(5)
const visible = computed(() => props.conflicts.slice((page.value - 1) * size.value, page.value * size.value))
</script>

<template>
  <ZConfirmDialog
    :model-value="true" :title="t('accounts.schedule.overwriteTitle')" :description="t('accounts.schedule.overlaps', { incoming: incoming.length, conflicts: conflicts.length })"
    destructive :cancel-text="t('accounts.schedule.cancel')" :confirm-text="t('accounts.schedule.overwrite')" @update:model-value="!$event && emit('close')" @confirm="emit('confirm')"
  >
    <div class="grid gap-3 text-z-sm font-normal text-z-text">
      <p class="m-0 flex items-center justify-between gap-2">
        <span>{{ t('accounts.schedule.incoming') }}</span><b class="tabular-nums">{{ intervalLabel(incoming[0]!) }}</b>
      </p>
      <ul class="m-0 grid list-none gap-2 p-0">
        <li v-for="{ original, remaining } in visible" :key="`${original.account}/${original.id}`" class="rounded-z bg-z-fill-quaternary px-3 py-2">
          <b v-if="names" class="mb-1 block wrap-anywhere">{{ names.get(original.account) }}</b>
          <div class="text-z-xs text-z-text-secondary">
            {{ `${t('accounts.schedule.original')} ` }}{{ intervalLabel(original) }}
          </div>
          <div class="text-z-xs">
            {{ remaining.length ? `${t('accounts.schedule.remains')} ${remaining.map(intervalLabel).join('、')}` : t('accounts.schedule.fullyReplaced') }}
          </div>
        </li>
      </ul>
      <ZPagination v-if="conflicts.length > 5" v-model:current-page="page" v-model:page-size="size" :total="conflicts.length" :page-sizes="[5, 10, 20]" />
    </div>
  </ZConfirmDialog>
</template>
