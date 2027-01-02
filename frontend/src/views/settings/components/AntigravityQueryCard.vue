<script setup lang="ts">
import { ZCard, ZFormItem, ZSegmented } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'

defineProps<{ disabled: boolean }>()
const scheduled = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const modes = computed(() => [
  {
    value: 'scheduled',
    label: t('settings.antigravityQueries.scheduled'),
    help: t('settings.antigravityQueries.help.scheduled'),
  },
  {
    value: 'manual',
    label: t('settings.antigravityQueries.manual'),
    help: t('settings.antigravityQueries.help.manual'),
  },
])
</script>

<template>
  <ZCard :header="t('settings.antigravityQueries.title')" :description="t('settings.antigravityQueries.description')">
    <ZFormItem
      prop="providerSettings.antigravity.backgroundRefresh"
      :label="t('settings.antigravityQueries.mode')"
      :description="t('settings.antigravityQueries.modeDescription')"
    >
      <template #label-extra>
        <HelpPopover wide :label="t('common.form.fieldHelp', { label: t('settings.antigravityQueries.mode') })">
          <div class="grid gap-3">
            <p>
              {{ t('settings.antigravityQueries.help.initial') }}
            </p>
            <dl class="m-0 grid gap-2">
              <div v-for="mode in modes" :key="mode.value">
                <dt class="font-emphasis text-z-text">
                  {{ mode.label }}
                </dt>
                <dd class="m-0">
                  {{ mode.help }}
                </dd>
              </div>
            </dl>
          </div>
        </HelpPopover>
      </template>
      <ZSegmented
        :model-value="scheduled ? 'scheduled' : 'manual'"
        :aria-label="t('settings.antigravityQueries.mode')"
        :options="modes"
        :disabled="disabled"
        @update:model-value="scheduled = $event === 'scheduled'"
      />
    </ZFormItem>
  </ZCard>
</template>
