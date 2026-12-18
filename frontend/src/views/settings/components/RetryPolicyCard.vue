<script setup lang="ts">
import type { OverloadWaitAction } from '@/api'

import { ZCard, ZFormItem, ZInput, ZInputTag, ZSegmented } from '@codex-proxy/ui'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { settingsLimits } from '../constants'

const { t } = useI18n({ useScope: 'global' })

const maxAccountRotations = defineModel<string>('maxAccountRotations', { required: true })
const maxSameAccountRetries = defineModel<string>('maxSameAccountRetries', { required: true })
const maxRetryAfterSeconds = defineModel<string>('maxRetryAfterSeconds', { required: true })
const overloadWaitAction = defineModel<OverloadWaitAction>('overloadWaitAction', { required: true })
const overloadRetryDelaysSeconds = defineModel<string[]>('overloadRetryDelaysSeconds', { required: true })
const overloadOptions = computed(() => [
  {
    value: 'return_error',
    label: t('settings.concurrency.returnError'),
    description: t('settings.concurrency.overload.returnHelp'),
  },
  {
    value: 'switch_account',
    label: t('settings.concurrency.trySwitch'),
    description: t('settings.concurrency.overload.switchHelp'),
  },
  {
    value: 'retry_same_account',
    label: t('settings.concurrency.overload.retry'),
    description: t('settings.concurrency.overload.retryHelp'),
  },
])
</script>

<template>
  <ZCard :header="t('settings.concurrency.retryTitle')" :description="t('settings.concurrency.retryDescription')" class="@container">
    <div class="grid min-w-0 gap-4.5 @md:grid-cols-2 @md:items-end @3xl:grid-cols-3 @5xl:grid-cols-[repeat(3,minmax(0,1fr))_minmax(15rem,1fr)_repeat(2,minmax(0,1fr))]">
      <ZFormItem class="col-span-full @3xl:col-span-1" :show-message="Boolean(maxAccountRotations.trim())" prop="maxAccountRotations" :label="t('settings.affinity.maxAccountSwitches')" :description="t('settings.affinity.switchLimitHelp')">
        <template #label-extra>
          <HelpPopover :label="t('settings.affinity.switchLimitTitle')">
            {{ t('settings.affinity.switchLimitExceptions') }}
          </HelpPopover>
        </template>
        <ZInput v-model="maxAccountRotations" :aria-label="t('settings.affinity.maxAccountSwitches')" type="number" v-bind="settingsLimits.maxAccountRotations" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(maxSameAccountRetries.trim())" prop="maxSameAccountRetries" :label="t('settings.concurrency.sameAccountRetries.label')" :description="t('settings.concurrency.sameAccountRetries.help')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.sameAccountRetries.helpTitle')">
            <div class="space-y-2">
              <p>
                {{ t('settings.concurrency.sameAccountRetries.scope') }}
              </p>
              <p>
                {{ t('settings.concurrency.sameAccountRetries.shared') }}
              </p>
              <p>
                {{ t('settings.concurrency.sameAccountRetries.exhausted') }}
              </p>
            </div>
          </HelpPopover>
        </template>
        <ZInput v-model="maxSameAccountRetries" :aria-label="t('settings.concurrency.sameAccountRetries.label')" type="number" v-bind="settingsLimits.maxSameAccountRetries" step="1" />
      </ZFormItem>
      <ZFormItem :show-message="Boolean(maxRetryAfterSeconds.trim())" prop="maxRetryAfterSeconds" :label="t('settings.concurrency.retryAfter.label')" :description="t('settings.concurrency.retryAfter.help')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.retryAfter.helpTitle')">
            <div class="space-y-2">
              <p>
                {{ t('settings.concurrency.retryAfter.waitLimit') }}
              </p>
              <p>
                {{ t('settings.concurrency.retryAfter.independent') }}
              </p>
              <p>
                {{ t('settings.concurrency.retryAfter.zeroLimit') }}
              </p>
              <p>
                {{ t('settings.concurrency.retryAfter.switchConditions') }}
              </p>
            </div>
          </HelpPopover>
        </template>
        <ZInput v-model="maxRetryAfterSeconds" :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.retryAfter.label') })" type="number" v-bind="settingsLimits.maxRetryAfterSeconds" step="1">
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInput>
      </ZFormItem>
      <ZFormItem class="col-span-full @3xl:col-span-1" :label="t('settings.concurrency.overload.label')" :description="t('settings.concurrency.overload.help')">
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.overload.helpTitle')" wide>
            <div class="grid gap-3">
              <p>{{ t('settings.concurrency.overload.scope') }}</p>
              <section v-for="option in overloadOptions" :key="option.value" class="grid gap-1">
                <h4 class="text-z-sm font-heavy text-z-text">
                  {{ option.label }}
                </h4>
                <p>{{ option.description }}</p>
              </section>
            </div>
          </HelpPopover>
        </template>
        <ZSegmented
          v-model="overloadWaitAction"
          :aria-label="t('settings.concurrency.overload.label')"
          :options="overloadOptions"
          class="w-full"
        />
      </ZFormItem>
      <ZFormItem
        class="col-span-full @3xl:col-span-2"
        prop="overloadRetryDelaysSeconds"
        :label="t('settings.concurrency.overload.delays')"
        :description="overloadWaitAction === 'retry_same_account' ? t('settings.concurrency.overload.delaysHelp') : t('settings.concurrency.overload.delaysInactive')"
      >
        <template #label-extra>
          <HelpPopover :label="t('settings.concurrency.overload.delaysTitle')" wide>
            <div class="grid gap-4">
              <section class="grid gap-2">
                <h4 class="text-z-sm font-heavy text-z-text">
                  {{ t('settings.concurrency.overload.conditionsTitle') }}
                </h4>
                <p>{{ t('settings.concurrency.overload.delayScope') }}</p>
                <p>{{ t('settings.concurrency.overload.delayAdvice') }}</p>
                <p>{{ t('settings.concurrency.retryAfter.independent') }}</p>
              </section>
              <section class="grid gap-2">
                <h4 class="text-z-sm font-heavy text-z-text">
                  {{ t('settings.concurrency.overload.intervalsTitle') }}
                </h4>
                <p>{{ t('settings.concurrency.overload.delayOrder') }}</p>
                <p>{{ t('settings.concurrency.overload.delayCount') }}</p>
                <p>{{ t('settings.concurrency.overload.delaySuccess') }}</p>
                <p class="rounded-z bg-z-fill-quaternary px-3 py-2 text-z-text">
                  {{ t('settings.concurrency.overload.delayExample') }}
                </p>
              </section>
              <section class="grid gap-2">
                <h4 class="text-z-sm font-heavy text-z-text">
                  {{ t('settings.concurrency.overload.stopTitle') }}
                </h4>
                <p>{{ t('settings.concurrency.overload.delayEmpty') }}</p>
                <p>{{ t('settings.concurrency.overload.delayStop') }}</p>
              </section>
            </div>
          </HelpPopover>
        </template>
        <ZInputTag
          v-model="overloadRetryDelaysSeconds"
          :aria-label="t('settings.units.inSeconds', { label: t('settings.concurrency.overload.delays') })"
          :placeholder="t('settings.concurrency.overload.placeholder')"
          inputmode="numeric"
          draggable
          collapse-tags
          collapse-tags-tooltip
        >
          <template #suffix>
            {{ t('settings.units.seconds') }}
          </template>
        </ZInputTag>
      </ZFormItem>
    </div>
  </ZCard>
</template>
