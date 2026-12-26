<script setup lang="ts">
import { ZCard, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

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
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-end">
      <ZFormItem :show-message="Boolean(maxWaitingPerKey.trim())" prop="maxWaitingPerKey" :label="t('settings.concurrency.keyQueueCapacity')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.keyQueueCapacity')" :content="t('settings.concurrency.keyQueueHelp')" />
        </template>
        <ZInput v-model="maxWaitingPerKey" :aria-label="t('settings.concurrency.keyQueueCapacity')" type="number" v-bind="settingsLimits.queueCapacity" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(keyQueueTimeoutSeconds.trim())" prop="keyQueueTimeoutSeconds" :label="t('settings.concurrency.keyTimeout')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.keyTimeout')" :content="t('settings.concurrency.keyTimeoutHelp')" />
        </template>
        <ZInput v-model="keyQueueTimeoutSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.keyTimeout') })" type="number" v-bind="settingsLimits.queueTimeoutSeconds" step="1">
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem :show-message="Boolean(maxWaitingPerAccount.trim())" prop="maxWaitingPerAccount" :label="t('settings.concurrency.accountQueueCapacity')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.accountQueueCapacity')" :content="t('settings.concurrency.accountQueueHelp')" />
        </template>
        <ZInput v-model="maxWaitingPerAccount" :aria-label="t('settings.concurrency.accountQueueCapacity')" type="number" v-bind="settingsLimits.queueCapacity" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(accountQueueTimeoutSeconds.trim())" prop="accountQueueTimeoutSeconds" :label="t('settings.concurrency.accountTimeout')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.accountTimeout')" :content="t('settings.concurrency.accountTimeoutHelp')" />
        </template>
        <ZInput v-model="accountQueueTimeoutSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.accountTimeout') })" type="number" v-bind="settingsLimits.queueTimeoutSeconds" step="1">
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem class="col-span-full" :label="t('settings.concurrency.queueFailure')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.queueFailureHelpTitle')">
            <div class="space-y-2">
              <p>{{ t('settings.concurrency.queueFailureDescription') }}</p>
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
