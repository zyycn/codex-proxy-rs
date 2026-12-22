<script setup lang="ts">
import type { AccountAffinity } from '@/api'

import { ZCard, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

const props = defineProps<{ disabled: boolean }>()

const { t } = useI18n({ useScope: 'global' })

const accountAffinity = defineModel<AccountAffinity | ''>({ required: true })
const affinityTtlHours = defineModel<string>('ttlHours', { required: true })
const migrateSessionOnAccountLoss = defineModel<boolean>('migrateSessionOnAccountLoss', { required: true })
const migrationOptions = computed(() => [
  {
    label: t('settings.affinity.autoMigrate'),
    value: 'migrate',
  },
  {
    label: t('settings.affinity.blockMigration'),
    value: 'block',
  },
])
const affinityOptions = computed(() => [
  {
    label: t('settings.affinity.modes.relaxed'),
    value: 'relaxed',
  },
  {
    label: t('settings.affinity.modes.preferred'),
    value: 'preferred',
  },
  {
    label: t('settings.affinity.modes.strict'),
    value: 'strict',
  },
])
</script>

<template>
  <ZCard :header="t('settings.affinity.title')" :description="t('settings.affinity.description')" class="@container">
    <div class="grid min-w-0 gap-4.5 @lg:grid-cols-[minmax(13.5rem,1.35fr)_0.8fr_1fr] @lg:items-end">
      <ZFormItem :show-message="false" prop="accountAffinity" :label="t('settings.affinity.mode')" :description="t('settings.affinity.policyHelp')">
        <template #label-extra>
          <HelpPopover :label="t('settings.affinity.accountAffinityInstructions')">
            <div class="space-y-2">
              <p>{{ t('settings.affinity.modes.relaxedHelp') }}</p>
              <p>{{ t('settings.affinity.modes.preferredHelp') }}</p>
              <p>{{ t('settings.affinity.modes.strictHelp') }}</p>
            </div>
          </HelpPopover>
        </template>
        <ZSegmented v-model="accountAffinity" :aria-label="t('settings.affinity.mode')" :options="affinityOptions" :disabled="props.disabled" class="w-full" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(affinityTtlHours.trim())" prop="sessionAffinityTtlHours" :label="t('settings.affinity.duration')" :description="t('settings.affinity.durationHelp')">
        <ZInput v-model="affinityTtlHours" :aria-label="t('settings.affinity.durationHours')" type="number" v-bind="settingsLimits.sessionAffinityTtlHours" step="1" :disabled="props.disabled">
          <template #suffix>
            {{ t('settings.affinity.hours') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem :show-message="false" :label="t('settings.affinity.accountLoss')" :description="t('settings.affinity.migrationScope')">
        <template #label-extra>
          <HelpPopover :label="t('settings.affinity.migrationTitle')">
            <div class="space-y-2">
              <p>{{ t('settings.affinity.accountLossHelp') }}</p>
              <p>{{ t('settings.affinity.blockMigrationHelp') }}</p>
            </div>
          </HelpPopover>
        </template>
        <ZSegmented
          :model-value="migrateSessionOnAccountLoss ? 'migrate' : 'block'"
          :aria-label="t('settings.affinity.accountLoss')"
          :options="migrationOptions"
          :disabled="props.disabled"
          class="w-full"
          @update:model-value="migrateSessionOnAccountLoss = $event === 'migrate'"
        />
      </ZFormItem>
    </div>
  </ZCard>
</template>
