<script setup lang="ts">
import { ZButton, ZInput, ZMenuItem, ZSelect } from '@codex-proxy/ui'

import { Download, Percent, Plus, RotateCcw, Search } from '@lucide/vue'
import { useI18n } from 'vue-i18n'
import BatchActionMenu from '@/components/BatchActionMenu.vue'
import ProviderSelect from '@/components/ProviderSelect.vue'
import { sourceLabels } from './model'

defineProps<{
  selectedCount: number
  disabled: boolean
  saving: boolean
  syncing: boolean
  providers: string[]
}>()

defineEmits<{ add: [], sync: [], setMultiplier: [], reset: [] }>()

const { t } = useI18n({ useScope: 'global' })

const search = defineModel<string>('search', { required: true })
const provider = defineModel<string>('provider', { required: true })
const source = defineModel<string>('source', { required: true })
</script>

<template>
  <div class="mb-3 shrink-0">
    <div class="flex flex-wrap items-center gap-2">
      <ZInput v-model="search" clearable :prefix-icon="Search" class="w-full sm:w-72" :placeholder="t('settings.pricing.searchModel')" :aria-label="t('settings.pricing.searchModelId')" />
      <div v-if="providers.length" class="min-w-0 max-w-full overflow-x-auto">
        <ProviderSelect
          v-model="provider"
          :aria-label="t('settings.pricing.modelProvider')"
          :providers="providers"
          :disabled="saving"
        />
      </div>
      <ZSelect v-model="source" class="w-32" :aria-label="t('settings.pricing.priceSource')" :options="[{ label: t('settings.pricing.allSources'), value: 'all' }, { label: sourceLabels.custom, value: 'custom' }, { label: sourceLabels.synced, value: 'synced' }, { label: sourceLabels.builtin, value: 'builtin' }]" />
      <div class="ml-auto flex max-w-full items-center gap-2">
        <span v-if="!selectedCount" aria-hidden="true" class="me-2 w-z-control" />
        <BatchActionMenu :count="selectedCount">
          <ZMenuItem :disabled="disabled || selectedCount > 500" @click="$emit('setMultiplier')">
            <template #icon>
              <Percent class="size-3.5 text-z-text-quaternary" />
            </template>
            {{ t('settings.pricing.setMultiplier') }}
          </ZMenuItem>
          <ZMenuItem :disabled="disabled || selectedCount > 500" @click="$emit('reset')">
            <template #icon>
              <RotateCcw class="size-3.5 text-z-text-quaternary" />
            </template>
            {{ t('settings.pricing.clearOverwrite') }}
          </ZMenuItem>
        </BatchActionMenu>
        <ZButton :loading="syncing" :disabled="disabled" :aria-label="t('settings.pricing.syncPriceList')" @click="$emit('sync')">
          <template #icon>
            <Download class="size-4" />
          </template>
          {{ t('settings.pricing.sync.action') }}
        </ZButton>
        <ZButton type="primary" :disabled="disabled" @click="$emit('add')">
          <template #icon>
            <Plus class="size-4" />
          </template>
          {{ t('settings.pricing.addModel') }}
        </ZButton>
      </div>
    </div>
  </div>
</template>
