<script setup lang="ts">
import type { ApiKey } from '@/api'

import { ZButton, ZDialog, ZSegmented } from '@codex-proxy/ui'
import { computed, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { resetApiKeyBudget } from '@/api'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { notification as ZNotification } from '@/plugins/notification'

import { dialogBusyProps } from '@/utils/dialog'
import ApiKeyBudgetAlignment from './ApiKeyBudgetAlignment.vue'

const props = defineProps<{ apiKey: ApiKey | null }>()

const emit = defineEmits<{ reset: [] }>()

const { t } = useI18n({ useScope: 'global' })

const open = defineModel<boolean>({ default: false })
const period = shallowRef('all')
const mode = shallowRef('reset')
const alignment = useTemplateRef<InstanceType<typeof ApiKeyBudgetAlignment>>('alignment')
const aligning = shallowRef(false)
const { loading: resetting, run } = useAsyncAction()
const loading = computed(() => resetting.value || aligning.value)
const modes = computed(() => [
  {
    value: 'reset',
    label: t('keys.actions.resetUsedCredit'),
  },
  {
    value: 'align',
    label: t('keys.alignment.title'),
  },
])
function finishAlignment() {
  open.value = false
  emit('reset')
}
const periods = computed(() => ([
  {
    label: t('common.values.all'),
    value: 'all',
  },
  {
    label: t('keys.budgetReset.dailyQuota'),
    value: 'daily',
  },
  {
    label: t('keys.budgetReset.weeklyQuota'),
    value: 'weekly',
  },
]))

watch(open, (value) => {
  if (value) {
    mode.value = 'reset'
    period.value = 'all'
    aligning.value = false
  }
})

async function resetBudget() {
  const key = props.apiKey
  const selectedPeriod = period.value
  if (!key || (selectedPeriod !== 'all' && selectedPeriod !== 'daily' && selectedPeriod !== 'weekly'))
    return
  await run(async () => {
    await resetApiKeyBudget({ id: key.id, period: selectedPeriod })
    open.value = false
    ZNotification.success({
      message: t('keys.budgetReset.keyQuotaReset'),
    })
    emit('reset')
  })
}
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('keys.budgetReset.title')"
    :description="mode === 'reset' ? t('keys.budgetReset.description') : t('keys.alignment.description')"
    width="28rem"
    v-bind="dialogBusyProps(loading)"
  >
    <div class="grid gap-5">
      <div class="grid min-w-0 gap-1.5">
        <span class="text-z-xs text-z-text-quaternary">{{ t('keys.budgetReset.targetKey') }}</span>
        <p class="m-0 wrap-break-word text-z text-z-text">
          {{ apiKey?.name }}
        </p>
      </div>

      <ZSegmented v-model="mode" class="w-full" :options="modes" :aria-label="t('keys.budgetReset.title')" :disabled="loading" />
      <ApiKeyBudgetAlignment v-if="mode === 'align' && apiKey && open" ref="alignment" :api-key="apiKey" @busy="aligning = $event" @saved="finishAlignment" />

      <fieldset v-if="mode === 'reset'" class="m-0 min-w-0 border-0 p-0" :disabled="loading">
        <legend class="mb-2.5 p-0 text-z-sm text-z-text-secondary">
          {{ t('keys.budgetReset.resetScope') }}
        </legend>
        <ZSegmented v-model="period" class="w-full" :aria-label="t('keys.budgetReset.resetScope')" :options="periods" :disabled="loading" />
      </fieldset>
    </div>

    <template #footer>
      <ZButton :disabled="loading" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton v-if="mode === 'align'" type="primary" :loading="aligning" :disabled="!alignment?.canSubmit" @click="alignment?.submit()">
        {{ t('keys.alignment.confirm') }}
      </ZButton>
      <ZButton v-else type="primary" :loading="resetting" :disabled="!apiKey" @click="resetBudget">
        {{ t('keys.budgetReset.confirmReset') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
