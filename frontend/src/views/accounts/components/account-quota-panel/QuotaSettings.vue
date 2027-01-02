<script setup lang="ts">
import type { FormRule } from '@codex-proxy/ui'
import type { Account, AccountQuotaBucketSettings, AccountQuotaWindow } from '@/api'
import { ZButton, ZDialog, ZForm, ZFormItem, ZInput, ZSelect, ZSwitch } from '@codex-proxy/ui'
import { SlidersHorizontal } from '@lucide/vue'
import { computed, ref, shallowRef, useId, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { batchUpdateAccounts, getAccountModels, getAccountQuota } from '@/api'
import { quotaWindowLabel } from '@/components/account-usage-window/presenter'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { dialogBusyProps } from '@/utils/dialog'
import { groupedAccountQuotaWindows, orderedPanelQuotaWindows } from '../../constants'
import QuotaActionButton from './QuotaActionButton.vue'

interface BucketDraft {
  key: string
  label: string
  window?: AccountQuotaWindow
  limit: string
  warmup: boolean
  model: string
}

const props = defineProps<{ account: Account }>()
const emit = defineEmits<{ accountUpdated: [account: Account] }>()
const { t } = useI18n({ useScope: 'global' })
const open = shallowRef(false)
const formId = useId()
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const draft = ref<BucketDraft[]>([])
const { loading, run } = useAsyncAction()
const { loading: loadingModels, run: loadModels } = useAsyncAction()
const models = shallowRef<Array<{ id: string, label: string }>>([])
const accountModelOptions = computed(() => {
  const options = new Map(models.value.map(model => [model.id, model.label]))
  for (const row of draft.value) {
    if (row.window?.accountWide && row.model && !options.has(row.model))
      options.set(row.model, row.model)
  }
  return Array.from(options, ([value, label]) => ({ value, label }))
})
const limitRule = computed<FormRule>(() => ({
  validator: (_rule, value: string) => value === '' || /^(?:[1-9]\d?|100)$/.test(value),
  message: t('accounts.quotaSettings.invalid'),
}))

function modelOptions(row: BucketDraft) {
  if (row.window?.accountWide)
    return accountModelOptions.value
  const ids = row.window?.modelIds ?? [row.model]
  return ids.map(id => ({ value: id, label: id }))
}

function modelRule(row: BucketDraft): FormRule | undefined {
  if (!row.window)
    return
  const group = row.window.modelIds
  return {
    required: true,
    validator: (_rule, value: string) => Boolean(value) && value === value.trim()
      && new TextEncoder().encode(value).length <= 128 && !/\p{Cc}/u.test(value)
      && (!group.length || group.includes(value)),
    message: group.length
      ? t('accounts.quotaSettings.groupModel')
      : t('accounts.quotaSettings.invalidModel'),
  }
}

function clearBucket(row: BucketDraft) {
  row.limit = ''
  row.warmup = false
  row.model = ''
}

async function edit() {
  formRef.value?.clearValidate()
  const eligible = props.account.quota.windows.filter(window => window.accountWide || window.modelIds.length > 0)
  const groups = groupedAccountQuotaWindows(orderedPanelQuotaWindows(eligible))
  const windows = new Map(groups.flatMap(group => group.windows).map(window => [window.key, window]))
  // 保存时整表替换，失去归属的旧桶仍须让用户选择保留或清除
  const keys = new Set([
    ...windows.keys(),
    ...Object.keys(props.account.quotaSettings),
  ])
  draft.value = Array.from(keys, (key) => {
    const window = windows.get(key)
    const displayWindow = window ?? props.account.quota.windows.find(item => item.key === key)
    const settings = props.account.quotaSettings[key]
    return {
      key,
      window,
      label: displayWindow
        ? quotaWindowLabel(displayWindow)
        : key,
      limit: settings?.limitPercent == null
        ? ''
        : String(settings.limitPercent),
      warmup: settings?.warmup != null,
      model: settings?.warmup?.model ?? '',
    }
  })
  open.value = true
  if (!eligible.some(window => window.accountWide))
    return
  const accountId = props.account.id
  await loadModels(async () => {
    const result = await getAccountModels({ accountId })
    if (props.account.id === accountId)
      models.value = result.models
  })
}

async function save() {
  if (loading.value || !draft.value.length || !await formRef.value?.validate().catch(() => false))
    return
  const accountId = props.account.id
  const settings: Record<string, AccountQuotaBucketSettings> = Object.fromEntries(draft.value
    .filter(row => row.limit !== '' || row.warmup)
    .map(row => [
      row.key,
      {
        limitPercent: row.limit === ''
          ? null
          : Number(row.limit),
        warmup: row.warmup
          ? {
              model: row.model.trim(),
            }
          : null,
      },
    ]))
  await run(async () => {
    await batchUpdateAccounts({
      accountIds: [accountId],
      quotaSettings: settings,
    })
    const { account } = await getAccountQuota({ accountId })
    if (props.account.id === accountId) {
      emit('accountUpdated', account)
      open.value = false
    }
  })
}
</script>

<template>
  <QuotaActionButton :label="t('accounts.quotaSettings.title')" aria-haspopup="dialog" :pressed="open" @click="edit">
    <SlidersHorizontal class="size-3.5" />
  </QuotaActionButton>
  <ZDialog v-model="open" :title="t('accounts.quotaSettings.title')" :description="t('accounts.quotaSettings.subtitle')" width="32rem" v-bind="dialogBusyProps(loading)">
    <ZForm :id="formId" ref="formElement" :model="draft" :validate-on-rule-change="false" class="gap-4" scroll-to-error focus-on-error novalidate @submit="save">
      <p v-if="!draft.length" class="m-0 text-z-sm text-z-text-secondary">
        {{ t('accounts.quotaSettings.empty') }}
      </p>
      <section v-for="(row, index) in draft" :key="row.key" class="grid gap-3 rounded-z bg-z-fill-quaternary p-3" :aria-label="row.label">
        <div class="flex items-center justify-between gap-3">
          <h3 class="m-0 min-w-0 wrap-anywhere text-z-sm font-heavy text-z-text">
            {{ row.label }}
          </h3>
          <ZSwitch
            v-if="row.window"
            v-model="row.warmup"
            size="small"
            inline-prompt
            class="w-18 shrink-0 [&:lang(en)]:w-28 [&:lang(ja)]:w-40"
            width="100%"
            :active-text="t('accounts.quotaSettings.warmup')"
            :inactive-text="t('accounts.quotaSettings.warmup')"
            :aria-label="`${row.label} · ${t('accounts.quotaSettings.warmup')}`"
            :disabled="loading"
          />
          <ZButton v-else size="small" :disabled="loading || (!row.limit && !row.warmup)" @click="clearBucket(row)">
            {{ t('accounts.quotaSettings.clear') }}
          </ZButton>
        </div>
        <p v-if="!row.window" class="m-0 text-z-sm text-z-text-secondary">
          {{ t('accounts.quotaSettings.unavailable') }}
        </p>
        <div class="grid gap-3 sm:grid-cols-2">
          <ZFormItem :label="t('accounts.quotaSettings.limit')" :prop="`${index}.limit`" :rules="limitRule">
            <ZInput v-model="row.limit" :validate-event="false" type="number" min="1" max="100" step="1" :aria-label="`${row.label} · ${t('accounts.quotaSettings.limit')}`" :placeholder="t('accounts.quotaSettings.unlimited')" :disabled="loading || !row.window" @update:model-value="formRef?.clearValidate(`${index}.limit`)">
              <template #suffix>
                %
              </template>
            </ZInput>
          </ZFormItem>
          <ZFormItem v-if="row.warmup" :label="t('accounts.quotaSettings.model')" :prop="`${index}.model`" :rules="modelRule(row)">
            <ZSelect v-model="row.model" :validate-event="false" class="w-full" :options="modelOptions(row)" :aria-label="`${row.label} · ${t('accounts.quotaSettings.model')}`" :placeholder="t('accounts.quotaSettings.modelPlaceholder')" :no-data-text="t('accounts.connectionTest.noModels')" :disabled="loading || loadingModels || !row.window" @update:model-value="formRef?.clearValidate(`${index}.model`)" />
          </ZFormItem>
        </div>
      </section>
    </ZForm>
    <template #footer>
      <ZButton :disabled="loading" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" native-type="submit" :form="formId" :disabled="!draft.length" :loading="loading">
        {{ t('common.actions.save') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
