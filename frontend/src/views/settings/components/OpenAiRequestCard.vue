<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui/select'
import type { OpenAiCorrelationScope, OpenAiRequestCountry } from '@/api'
import { ZCard, ZFormItem, ZInput, ZSegmented, ZSelect } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import CountryCodeField from '@/components/CountryCodeField.vue'
import HelpPopover from '@/components/HelpPopover.vue'

defineProps<{ disabled: boolean }>()

const { t } = useI18n({ useScope: 'global' })
const requestCountry = defineModel<OpenAiRequestCountry>('requestCountry', { required: true })
const correlationScope = defineModel<OpenAiCorrelationScope>('correlationScope', { required: true })
const residency = defineModel<string>('residency', { required: true })
const accountRoutingOverride = defineModel<string>('accountRoutingOverride', { required: true })
const correlationScopes = computed(() => [
  {
    value: 'client_account',
    label: t('settings.requestOptions.perAccount'),
    help: t('settings.requestOptions.perAccountHelp'),
  },
  {
    value: 'client_key',
    label: t('settings.requestOptions.acrossAccounts'),
    help: t('settings.requestOptions.acrossAccountsHelp'),
  },
])
const modes = computed<Array<SelectOption<OpenAiRequestCountry['mode']> & { help: string }>>(() => [
  {
    value: 'follow_location',
    label: t('settings.location.countryModes.follow_location'),
    help: t('settings.location.countryHints.follow_location'),
  },
  {
    value: 'default',
    label: t('settings.location.countryModes.default'),
    help: t('settings.location.countryHints.default'),
  },
  {
    value: 'passthrough',
    label: t('settings.location.countryModes.passthrough'),
    help: t('settings.location.countryHints.passthrough'),
  },
  {
    value: 'custom',
    label: t('settings.location.countryModes.custom'),
    help: t('settings.location.countryHints.custom'),
  },
])

function setMode(mode: OpenAiRequestCountry['mode'] | undefined) {
  if (mode && mode !== requestCountry.value.mode) {
    requestCountry.value = mode === 'custom'
      ? { mode, country: '' }
      : { mode }
  }
}
</script>

<template>
  <ZCard class="@container" :header="t('settings.requestOptions.title')" :description="t('settings.requestOptions.description')">
    <div
      class="grid min-w-0 gap-4.5 @lg:grid-cols-2 @min-[40rem]:grid-cols-[minmax(9.5rem,1fr)_minmax(0,1fr)_minmax(0,1.2fr)_minmax(min-content,1.5fr)]"
      :class="requestCountry.mode === 'custom'
        ? 'items-start @min-[46rem]:items-end @min-[46rem]:grid-cols-[minmax(6.5rem,1fr)_minmax(9rem,1.2fr)_repeat(2,minmax(0,1fr))_minmax(min-content,1.6fr)]'
        : 'items-end'"
    >
      <div class="grid min-w-0 gap-4.5 @min-[46rem]:contents">
        <ZFormItem prop="openaiRequestSettings.requestCountry" :label="t('settings.location.requestCountry')">
          <template #label-extra>
            <HelpPopover :label="t('settings.location.countryHelp')">
              <p class="mb-2 font-emphasis text-z-text">
                {{ t('settings.location.requestCountryScope') }}
              </p>
              <dl class="grid grid-cols-[auto_1fr] gap-x-3 gap-y-2">
                <template v-for="mode in modes" :key="mode.value">
                  <dt class="font-emphasis text-z-text">
                    {{ mode.label }}
                  </dt>
                  <dd>{{ mode.help }}</dd>
                </template>
              </dl>
            </HelpPopover>
          </template>
          <ZSelect :model-value="requestCountry.mode" :options="modes" :aria-label="t('settings.location.requestCountry')" :disabled="disabled" @update:model-value="setMode" />
        </ZFormItem>
        <CountryCodeField
          v-if="requestCountry.mode === 'custom'"
          :model-value="requestCountry.country"
          form-prop="openaiRequestSettings.requestCountry.country"
          :label="t('settings.location.customCountryCode')"
          :disabled="disabled"
          @update:model-value="requestCountry = { mode: 'custom', country: $event }"
        />
      </div>
      <ZFormItem prop="openaiRequestSettings.residency" :label="t('settings.requestOptions.residency')">
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.requestOptions.residency') })" :content="t('settings.requestOptions.residencyHelp')" />
        </template>
        <ZInput v-model="residency" :aria-label="t('settings.requestOptions.residency')" :placeholder="t('settings.requestOptions.residencyPlaceholder')" :disabled="disabled" clearable />
      </ZFormItem>
      <ZFormItem prop="openaiRequestSettings.accountRoutingOverride" :label="t('settings.requestOptions.accountRoutingOverride')">
        <template #label-extra>
          <HelpPopover :label="t('common.form.fieldHelp', { label: t('settings.requestOptions.accountRoutingOverride') })" :content="t('settings.requestOptions.accountRoutingOverrideHelp')" />
        </template>
        <ZInput v-model="accountRoutingOverride" :aria-label="t('settings.requestOptions.accountRoutingOverride')" :placeholder="t('settings.requestOptions.accountRoutingPlaceholder')" :disabled="disabled" clearable />
      </ZFormItem>
      <ZFormItem prop="openaiRequestSettings.correlationScope" :label="t('settings.requestOptions.correlationScope')">
        <template #label-extra>
          <HelpPopover wide :label="t('common.form.fieldHelp', { label: t('settings.requestOptions.correlationScope') })">
            <dl class="grid gap-2">
              <div v-for="scope in correlationScopes" :key="scope.value">
                <dt class="font-emphasis text-z-text">
                  {{ scope.label }}
                </dt>
                <dd>{{ scope.help }}</dd>
              </div>
            </dl>
            <p class="mt-2">
              {{ t('settings.requestOptions.correlationScopeHelp') }}
            </p>
          </HelpPopover>
        </template>
        <ZSegmented v-model="correlationScope" :options="correlationScopes" :aria-label="t('settings.requestOptions.correlationScope')" :disabled="disabled" class="w-full" />
      </ZFormItem>
    </div>
  </ZCard>
</template>
