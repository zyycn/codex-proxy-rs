<script setup lang="ts">
import { ZCard, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const maxConcurrentPerAccount = defineModel<string>('maxConcurrentPerAccount', { required: true })
const maxWaitingPerKey = defineModel<string>('maxWaitingPerKey', { required: true })
const maxWaitingPerAccount = defineModel<string>('maxWaitingPerAccount', { required: true })
const keyQueueTimeoutSeconds = defineModel<string>('keyQueueTimeoutSeconds', { required: true })
const accountQueueTimeoutSeconds = defineModel<string>('accountQueueTimeoutSeconds', { required: true })
const switchAccountOnQueueFailure = defineModel<boolean>('switchAccountOnQueueFailure', { required: true })
const queueFailureOptions = computed(() => [
  {
    value: 'reject',
    label: t('settings.concurrency.returnError'),
  },
  {
    value: 'switch',
    label: t('settings.concurrency.trySwitch'),
  },
])
</script>

<template>
  <ZCard :header="t('settings.concurrency.title')" :description="t('settings.concurrency.description')" class="@container">
    <div class="grid min-w-0 gap-4.5 @lg:grid-cols-2 @lg:items-end @3xl:grid-cols-3 @min-[96rem]:grid-cols-6">
      <ZFormItem
        class="col-span-full @3xl:col-span-1"
        :show-message="Boolean(maxConcurrentPerAccount.trim())"
        prop="maxConcurrentPerAccount"
        :label="t('settings.concurrency.accountLimit.label')"
        :description="t('settings.concurrency.accountLimit.help')"
      >
        <ZInput
          v-model="maxConcurrentPerAccount"
          :aria-label="t('settings.concurrency.accountLimit.label')"
          type="number"
          v-bind="settingsLimits.maxConcurrentPerAccount"
          step="1"
        />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(maxWaitingPerKey.trim())" prop="maxWaitingPerKey" :label="t('settings.concurrency.keyQueueCapacity')" :description="t('settings.concurrency.keyQueueHelp')">
        <ZInput v-model="maxWaitingPerKey" :aria-label="t('settings.concurrency.keyQueueCapacity')" type="number" v-bind="settingsLimits.queueCapacity" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(keyQueueTimeoutSeconds.trim())" prop="keyQueueTimeoutSeconds" :label="t('settings.concurrency.keyTimeout')" :description="t('settings.concurrency.keyTimeoutHelp')">
        <ZInput v-model="keyQueueTimeoutSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.keyTimeout') })" type="number" v-bind="settingsLimits.queueTimeoutSeconds" step="1">
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem :show-message="Boolean(maxWaitingPerAccount.trim())" prop="maxWaitingPerAccount" :label="t('settings.concurrency.accountQueueCapacity')" :description="t('settings.concurrency.accountQueueHelp')">
        <ZInput v-model="maxWaitingPerAccount" :aria-label="t('settings.concurrency.accountQueueCapacity')" type="number" v-bind="settingsLimits.queueCapacity" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(accountQueueTimeoutSeconds.trim())" prop="accountQueueTimeoutSeconds" :label="t('settings.concurrency.accountTimeout')" :description="t('settings.concurrency.accountTimeoutHelp')">
        <ZInput v-model="accountQueueTimeoutSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.accountTimeout') })" type="number" v-bind="settingsLimits.queueTimeoutSeconds" step="1">
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem class="col-span-full @3xl:col-span-1" :label="t('settings.concurrency.queueFailure')" :description="t('settings.concurrency.queueFailureDescription')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.queueFailureHelpTitle')">
            <div class="space-y-2">
              <p>
                {{ t('settings.concurrency.queueFailureHelp') }}
              </p>
              <p>
                {{ t('settings.concurrency.queueFailureAttempt') }}
              </p>
              <p>
                {{ t('settings.concurrency.queueFailureRestrictions') }}
              </p>
              <p>
                {{ t('settings.concurrency.queueContinuation') }}
              </p>
            </div>
          </HelpPopover>
        </template>
        <ZSegmented
          :model-value="switchAccountOnQueueFailure ? 'switch' : 'reject'"
          :aria-label="t('settings.concurrency.queueFailure')"
          :options="queueFailureOptions"
          class="w-full"
          @update:model-value="switchAccountOnQueueFailure = $event === 'switch'"
        />
      </ZFormItem>
    </div>
  </ZCard>
</template>
