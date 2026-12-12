<script setup lang="ts">
import type { PaginationState } from '@codex-proxy/ui'

import { defineTableColumns, ZFormItem as FormItem, ZAlert, ZAvatar, ZBadge, ZButton, ZCard, ZCheckbox, ZColorPicker, ZEmpty, ZForm, ZIconButton, ZInput, ZInputNumber, ZInputTag, ZMenuItem, ZMotionIcon, ZPagination, ZPopover, ZProgress, ZRadio, ZSegmented, ZSelect, ZSkeleton, ZSlider, ZSwitch, ZTable, ZTag, ZTextarea } from '@codex-proxy/ui'

import {
  Bell,
  Download,
  Info,
  KeyRound,
  MoreHorizontal,
  Plus,
  Search,
  Trash2,
} from '@lucide/vue'

import { computed, shallowRef } from 'vue'

import { useI18n } from 'vue-i18n'
import AppBrandMark from '@/components/AppBrandMark.vue'
import { formatProviderLabel } from '@/providers/catalog'

const { t } = useI18n({ useScope: 'global' })

interface PreviewTableRow {
  id: string
  account: string
  provider: string
  status: 'active' | 'rate_limited' | 'disabled' | 'error'
  requests: string
  latency: string
  updatedAt: string
}

// 示例文案随语言变化，用户编辑后保留输入内容
const notes = shallowRef<string>()
const brandColor = shallowRef('#5983F4')
const invalidKey = shallowRef('sk-invalid')
const provider = shallowRef('openai')
const view = shallowRef('all')
const notifications = shallowRef(true)
const autoRotate = shallowRef(false)
const selected = shallowRef(true)
const partialSelected = shallowRef(false)
const controlHeight = shallowRef(38)
const syncTagVisible = shallowRef(true)

const providerOptions = computed(() => ([
  {
    label: formatProviderLabel('openai'),
    value: 'openai',
  },
  {
    label: formatProviderLabel('xai'),
    value: 'xai',
  },
  {
    label: t('appearance.preview.components.allPlatforms'),
    value: 'all',
  },
]))
const viewOptions = computed(() => ([
  {
    label: t('common.values.all'),
    value: 'all',
  },
  {
    label: t('common.status.healthy'),
    value: 'active',
  },
  {
    label: t('appearance.preview.components.restricted'),
    value: 'limited',
  },
]))
const themeSwatches = [
  { label: 'Container', className: 'bg-z-bg-container' },
  { label: 'Fill Alter', className: 'bg-z-fill-alter' },
  { label: 'Elevated', className: 'bg-z-bg-elevated' },
  { label: 'Accent', className: 'bg-z-primary' },
  { label: 'Success', className: 'bg-z-success' },
  { label: 'Warning', className: 'bg-z-warning' },
  { label: 'Error', className: 'bg-z-error' },
]
const progressItems = computed(() => ([
  {
    label: t('appearance.preview.components.accountAvailability'),
    value: '94%',
    percentage: 94,
  },
  {
    label: t('appearance.preview.components.todaySQuota'),
    value: '68%',
    percentage: 68,
  },
  {
    label: t('appearance.preview.components.batchImport'),
    value: '12 / 20',
    percentage: 60,
  },
]))
const tableColumns = computed(() => (defineTableColumns<PreviewTableRow>([
  {
    key: 'account',
    label: t('accounts.account'),
    kind: 'identity',
    size: '3xl',
  },
  {
    key: 'provider',
    label: t('appearance.preview.components.platform'),
    kind: 'status',
    size: 'md',
  },
  {
    key: 'status',
    label: t('common.fields.status'),
    kind: 'status',
    size: 'md',
  },
  {
    key: 'requests',
    label: t('appearance.preview.components.requestToday'),
    kind: 'numeric',
    size: 'lg',
  },
  {
    key: 'latency',
    label: t('usage.firstTokenLatency'),
    kind: 'numeric',
    size: 'lg',
  },
  {
    key: 'updatedAt',
    label: t('appearance.preview.components.recentlyUsed'),
    kind: 'datetime',
    size: 'lg',
  },
])))
const tableRows = computed<PreviewTableRow[]>(() => ([
  {
    id: 'relay',
    account: 'relay@example.com',
    provider: formatProviderLabel('openai'),
    status: 'active',
    requests: '12,840',
    latency: '228 ms',
    updatedAt: t('appearance.preview.components.justNow'),
  },
  {
    id: 'gateway',
    account: 'gateway@example.com',
    provider: formatProviderLabel('xai'),
    status: 'active',
    requests: '9,462',
    latency: '316 ms',
    updatedAt: t('common.time.minutesAgo', { count: 2 }),
  },
  {
    id: 'quota',
    account: 'quota@example.com',
    provider: formatProviderLabel('openai'),
    status: 'rate_limited',
    requests: '7,318',
    latency: '486 ms',
    updatedAt: t('common.time.minutesAgo', { count: 5 }),
  },
  {
    id: 'batch',
    account: 'batch@example.com',
    provider: formatProviderLabel('openai'),
    status: 'active',
    requests: '5,904',
    latency: '264 ms',
    updatedAt: t('common.time.minutesAgo', { count: 8 }),
  },
  {
    id: 'fallback',
    account: 'fallback@example.com',
    provider: formatProviderLabel('xai'),
    status: 'error',
    requests: '3,172',
    latency: '—',
    updatedAt: t('common.time.minutesAgo', { count: 12 }),
  },
  {
    id: 'disabled',
    account: 'disabled@example.com',
    provider: formatProviderLabel('openai'),
    status: 'disabled',
    requests: '0',
    latency: '—',
    updatedAt: t('appearance.preview.components.hoursAgo'),
  },
]))
const pagination: PaginationState = {
  currentPage: 2,
  pageSize: 20,
  total: 1_182,
}

const statusLabels = computed(() => ({
  active: t('common.status.healthy'),
  rate_limited: t('common.status.rateLimited'),
  disabled: t('common.status.disabled'),
  error: t('common.status.error'),
}))

function statusClass(status: PreviewTableRow['status']) {
  if (status === 'active')
    return 'bg-z-success-container text-z-success-on-container'
  if (status === 'rate_limited')
    return 'bg-z-warning-container text-z-warning-on-container'
  if (status === 'error')
    return 'bg-z-error-container text-z-error-on-container'
  return 'bg-z-fill-tertiary text-z-text-secondary'
}
</script>

<template>
  <div class="grid h-full min-w-0 grid-rows-[auto_auto_auto_minmax(0,1fr)_auto] gap-5 bg-z-bg-layout">
    <header class="flex items-center justify-between gap-8 px-1">
      <div class="min-w-0">
        <p class="m-0 font-mono text-z-xs font-heavy tracking-[0.16em] text-z-primary-text uppercase">
          {{ t('appearance.preview.components.eyebrow') }}
        </p>
        <h1 class="mt-2 mb-0 text-[30px] leading-none font-extrabold text-z-text">
          {{ t('appearance.preview.components.componentOverview') }}
        </h1>
        <p class="mt-2 mb-0 text-z font-emphasis text-z-text-secondary">
          {{ t('appearance.preview.components.description') }}
        </p>
      </div>

      <div class="flex shrink-0 items-center gap-6">
        <AppBrandMark class="size-12 shrink-0 rounded-z-lg" aria-hidden="true" />
        <div class="flex items-center gap-5" :aria-label="t('appearance.preview.components.currentThemeSemanticColor')">
          <div
            v-for="item in themeSwatches"
            :key="item.label"
            class="grid justify-items-center gap-1.5"
          >
            <span class="size-6 rounded-z shadow-z-tertiary" :class="item.className" />
            <span class="font-mono text-[10px] font-heavy text-z-text-quaternary">{{ item.label }}</span>
          </div>
        </div>
      </div>
    </header>

    <section class="grid min-w-0 grid-cols-12 gap-6" :aria-label="t('appearance.preview.components.basicControlComponents')">
      <ZCard padding="compact" class="col-span-7 h-full min-w-0" :header="t('appearance.preview.components.buttonsAndActions')" description="ZButton · ZIconButton · ZMotionIcon · ZBadge">
        <template #body>
          <div class="grid flex-1 content-start gap-6">
            <div>
              <p class="mt-0 mb-3 font-mono text-z-xs font-heavy text-z-text-quaternary">
                {{ t('appearance.preview.components.buttonLabel') }}
              </p>
              <div class="flex flex-wrap items-center gap-3">
                <ZButton type="primary">
                  <template #icon>
                    <Plus class="size-4" />
                  </template>
                  {{ t('appearance.preview.components.createAccount') }}
                </ZButton>
                <ZButton>
                  <template #icon>
                    <Download class="size-4" />
                  </template>
                  {{ t('appearance.preview.components.exportData') }}
                </ZButton>
                <ZButton variant="text">
                  {{ t('appearance.preview.components.dealWithItLater') }}
                </ZButton>
                <ZButton type="danger" variant="plain">
                  <template #icon>
                    <Trash2 class="size-4" />
                  </template>
                  {{ t('common.actions.delete') }}
                </ZButton>
              </div>
            </div>

            <div class="grid grid-cols-[1fr_auto] items-end gap-5 rounded-z-lg bg-z-fill-quaternary p-4">
              <div>
                <p class="mt-0 mb-3 text-z-sm font-heavy text-z-text-secondary">
                  {{ t('appearance.preview.components.sizeAndDisabledStatus') }}
                </p>
                <div class="flex flex-wrap items-center gap-3">
                  <ZButton size="small" type="primary">
                    {{ t('common.sizes.small') }}
                  </ZButton>
                  <ZButton size="default" type="primary">
                    {{ t('common.sizes.medium') }}
                  </ZButton>
                  <ZButton size="large" type="primary">
                    {{ t('common.sizes.large') }}
                  </ZButton>
                  <ZButton disabled>
                    {{ t('appearance.preview.components.inoperable') }}
                  </ZButton>
                  <ZButton loading>
                    {{ t('appearance.preview.components.processing') }}
                  </ZButton>
                </div>
              </div>
              <div class="flex items-center gap-2">
                <ZBadge is-dot :hidden="!notifications">
                  <ZIconButton :aria-label="t('appearance.preview.components.notification')" variant="solid">
                    <ZMotionIcon>
                      <Bell />
                    </ZMotionIcon>
                  </ZIconButton>
                </ZBadge>
                <ZIconButton :aria-label="t('appearance.preview.components.moreActions')" variant="solid">
                  <MoreHorizontal />
                </ZIconButton>
                <ZIconButton :aria-label="t('appearance.preview.components.deleteRecord')" type="danger">
                  <Trash2 />
                </ZIconButton>
              </div>
            </div>
          </div>
        </template>
      </ZCard>

      <ZCard padding="compact" class="col-span-5 h-full min-w-0" :header="t('appearance.preview.components.formsAndInput')" description="ZInput · ZInputTag · ZSelect · ZInputNumber · ZSlider · ZTextarea · ZColorPicker">
        <template #body>
          <ZForm class="grid-cols-2 gap-3!">
            <ZInputTag :model-value="[t('appearance.preview.components.relayAccount'), 'OAuth']" :aria-label="t('appearance.preview.components.searchAccount')" />
            <ZSelect v-model="provider" :aria-label="t('appearance.preview.components.choosePlatform')" :options="providerOptions" />
            <!-- 画板用于拖拽，静态展示错误输入框获得焦点后的反馈。 -->
            <ZInput
              v-model="invalidKey"
              :aria-label="t('appearance.preview.components.accessKeyErrorExample')"
              aria-invalid="true"
              class="[--z-color-error-container:var(--z-input-error-active-bg)] [--z-input-shadow:var(--z-input-error-active-shadow)]"
            >
              <template #prefix>
                <KeyRound class="size-4" />
              </template>
            </ZInput>
            <ZInput :model-value="t('appearance.preview.components.notEditable')" :aria-label="t('appearance.preview.components.disableInputBox')" disabled />
            <FormItem :label="t('appearance.preview.components.brandColors')">
              <ZColorPicker
                v-model="brandColor"
                :aria-label="t('appearance.preview.components.editBrandColors')"
                :predefine="['#5983F4', '#0F766E', '#7C3AED', '#475569']"
              />
            </FormItem>
            <FormItem :label="t('appearance.preview.components.schedulingNotes')">
              <ZTextarea :model-value="notes ?? t('appearance.preview.components.stickyHelp')" :aria-label="t('appearance.preview.components.schedulingNotes')" :rows="2" @update:model-value="notes = $event" />
            </FormItem>
            <FormItem class="col-span-2" :label="t('appearance.preview.components.controlHeight')">
              <div class="flex items-center gap-3">
                <ZInputNumber
                  v-model="controlHeight"
                  size="small"
                  :aria-label="t('appearance.preview.components.componentExampleControlHeight')"
                  :min="28"
                  :max="52"
                  unit="px"
                />
                <ZSlider
                  v-model="controlHeight"
                  class="min-w-0 flex-1"
                  :aria-label="t('appearance.preview.components.componentExampleControlHeight')"
                  :min="28"
                  :max="52"
                  unit="px"
                />
              </div>
            </FormItem>
          </ZForm>
        </template>
      </ZCard>
    </section>

    <section class="grid min-w-0 grid-cols-12 gap-6" :aria-label="t('appearance.preview.components.choiceAndFeedbackComponents')">
      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.selectAndSwitch')" description="ZSegmented · ZSwitch · ZCheckbox · ZRadio">
        <template #body>
          <div class="grid gap-5">
            <ZSegmented v-model="view" :aria-label="t('appearance.preview.components.accountView')" :options="viewOptions" class="w-full" />
            <div class="flex flex-wrap items-center gap-x-7 gap-y-4">
              <ZSwitch v-model="notifications" :label="t('appearance.preview.components.realTimeNotification')" />
              <ZSwitch v-model="autoRotate" :label="t('appearance.preview.components.automaticRotation')" />
              <ZCheckbox v-model="selected" :label="t('appearance.preview.components.selectCurrentPage')" />
              <ZCheckbox v-model="partialSelected" :label="t('appearance.preview.components.partialSelection')" indeterminate />
            </div>
            <!-- 画板接管指针用于拖拽，三个状态同时展示，方便对比草稿配色。 -->
            <div class="grid grid-cols-3 gap-3" inert>
              <ZRadio model-value="selected" value="selected" :label="t('appearance.preview.components.optionSelected')" class="rounded-z bg-z-option-card-selected px-3 py-2 text-z-primary-on-container shadow-z-tertiary" />
              <ZRadio model-value="selected" value="hover" :label="t('appearance.preview.components.optionHover')" class="rounded-z bg-z-option-card-hover px-3 py-2 text-z-primary-on-container" />
              <ZRadio model-value="selected" value="normal" :label="t('appearance.preview.components.optionNormal')" class="rounded-z bg-z-option-card px-3 py-2" />
            </div>
          </div>
        </template>
      </ZCard>

      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.feedbackSemantics')" :description="t('appearance.preview.components.feedbackTypes')">
        <template #body>
          <div class="grid gap-2">
            <ZAlert type="success" :title="t('appearance.preview.components.themeSettingsSaved')" show-icon :closable="false" />
            <ZAlert type="warning" :title="t('appearance.preview.components.quotaOfAccountsIsCloseToUpper')" show-icon :closable="false" />
            <ZAlert type="error" :title="t('appearance.preview.components.connectionTestFailed')" show-icon :closable="false" />
            <ZAlert type="info" :title="t('appearance.preview.components.schedulingNotice')" show-icon :closable="false" />
          </div>
        </template>
      </ZCard>

      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.statusAndProgress')" description="ZTag · ZProgress">
        <template #body>
          <div class="grid gap-4">
            <div class="flex flex-wrap gap-2">
              <ZTag type="success" round>
                {{ t('appearance.preview.components.runningNormally') }}
              </ZTag>
              <ZTag type="warning" round>
                {{ t('appearance.preview.components.quotaLimited') }}
              </ZTag>
              <ZTag type="danger" round>
                {{ t('appearance.preview.components.needToBeProcessed') }}
              </ZTag>
              <ZTag v-if="syncTagVisible" type="info" round closable @close="syncTagVisible = false">
                {{ t('appearance.preview.components.synchronizing') }}
              </ZTag>
              <ZButton v-else size="small" variant="text" @click="syncTagVisible = true">
                {{ t('appearance.preview.components.restoreTag') }}
              </ZButton>
            </div>
            <div v-for="item in progressItems" :key="item.label" class="grid gap-2">
              <div class="flex justify-between text-z-sm font-heavy text-z-text-secondary">
                <span>{{ item.label }}</span><span class="font-mono text-z-text">{{ item.value }}</span>
              </div>
              <ZProgress :percentage="item.percentage" :aria-label="item.label" :stroke-width="8" :show-text="false" />
            </div>
          </div>
        </template>
      </ZCard>
    </section>

    <ZCard padding="compact" class="h-full min-w-0" :header="t('appearance.preview.components.dataTable')" :description="t('appearance.preview.components.tableComponents')">
      <template #actions>
        <ZInput :aria-label="t('appearance.preview.components.filterForm')" size="small" :placeholder="t('appearance.preview.components.filterAccounts')" class="w-64">
          <template #prefix>
            <Search class="size-3.5" />
          </template>
        </ZInput>
      </template>
      <template #body>
        <div class="grid min-h-0 flex-1 grid-rows-[minmax(0,1fr)_auto]">
          <ZTable :columns="tableColumns" :data="tableRows">
            <template #account="{ row }">
              <div class="grid gap-1">
                <strong class="font-mono text-z-sm text-z-text">{{ row.account }}</strong>
                <span class="text-[10px] font-emphasis text-z-text-quaternary">credential_{{ row.id }}</span>
              </div>
            </template>
            <template #status="{ row }">
              <span class="inline-flex rounded-full px-2.5 py-1 text-z-xs font-heavy" :class="statusClass(row.status)">
                {{ statusLabels[row.status] }}
              </span>
            </template>
          </ZTable>
          <ZPagination v-bind="pagination" :disabled="false" />
        </div>
      </template>
    </ZCard>

    <section class="grid min-w-0 grid-cols-12 gap-6" :aria-label="t('appearance.preview.components.boundaryStateComponent')">
      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.emptyState')" description="ZEmpty · ZButton">
        <template #body>
          <ZEmpty :title="t('appearance.preview.components.noMatchingAccountYet')" :description="t('appearance.preview.components.emptyHelp')" class="flex-1">
            <template #action>
              <ZButton size="small" type="primary">
                {{ t('appearance.preview.components.addAccount') }}
              </ZButton>
            </template>
          </ZEmpty>
        </template>
      </ZCard>

      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.loadingAndSkeleton')" :description="t('appearance.preview.components.loadingComponents')">
        <template #body>
          <div class="grid flex-1 content-between gap-5 rounded-z-lg bg-z-fill-quaternary p-4">
            <div class="grid gap-4">
              <div class="flex items-center gap-3">
                <ZSkeleton class="size-10 shrink-0" />
                <div class="grid flex-1 gap-2">
                  <ZSkeleton shape="text" class="w-2/5" />
                  <ZSkeleton shape="text" class="h-2.5 w-3/5 opacity-60" />
                </div>
              </div>
              <ZSkeleton class="h-18 opacity-60" />
              <div class="grid grid-cols-3 gap-3">
                <ZSkeleton v-for="index in 3" :key="index" class="h-12 opacity-60" />
              </div>
            </div>
            <div class="flex items-center justify-between">
              <span class="text-z-sm font-emphasis text-z-text-secondary">{{ t('appearance.preview.components.synchronizingAccountStatus') }}</span>
              <ZButton size="small" loading>
                {{ t('appearance.preview.components.synchronizing') }}
              </ZButton>
            </div>
          </div>
        </template>
      </ZCard>

      <ZCard padding="compact" class="col-span-4 h-full min-w-0" :header="t('appearance.preview.components.overlaysAndMenus')" description="ZAvatar · ZPopover · ZMenuItem">
        <template #body>
          <div class="grid min-w-0 flex-1 grid-rows-[auto_1fr_auto] overflow-hidden rounded-z-lg bg-z-bg-container p-4">
            <div class="flex items-center gap-3 rounded-z bg-z-fill-quaternary px-4 py-3">
              <ZAvatar size="small" alt="relay">
                R
              </ZAvatar>
              <div class="min-w-0 flex-1">
                <strong class="block text-z-sm text-z-text">relay@example.com</strong>
                <span class="mt-1 block text-[10px] text-z-text-quaternary">{{ formatProviderLabel('openai') }} · OAuth</span>
              </div>
              <ZPopover>
                <template #reference>
                  <ZIconButton :aria-label="t('appearance.preview.components.accountOperation')" variant="solid">
                    <MoreHorizontal />
                  </ZIconButton>
                </template>
                <div class="w-64 max-w-full p-2">
                  <ZMenuItem>{{ t('appearance.preview.components.editAccount') }}</ZMenuItem>
                  <ZMenuItem>{{ t('accounts.connectionTest.title') }}</ZMenuItem>
                  <ZMenuItem type="danger">
                    {{ t('appearance.preview.components.deactivateAccount') }}
                  </ZMenuItem>
                </div>
              </ZPopover>
            </div>

            <div class="mt-3 ml-auto w-64 max-w-full self-start rounded-z-lg bg-z-bg-elevated p-2 shadow-z-popover">
              <ZMenuItem>
                <template #icon>
                  <KeyRound class="size-3.5" />
                </template>
                {{ t('appearance.preview.components.editAccount') }}
              </ZMenuItem>
              <ZMenuItem>
                <template #icon>
                  <Info class="size-3.5" />
                </template>
                {{ t('accounts.connectionTest.title') }}
              </ZMenuItem>
              <ZMenuItem type="danger">
                <template #icon>
                  <Trash2 class="size-3.5" />
                </template>
                {{ t('appearance.preview.components.deactivateAccount') }}
              </ZMenuItem>
            </div>

            <div class="flex min-w-0 items-center gap-3 rounded-z bg-z-bg-spotlight px-4 py-3 text-z-text-light-solid shadow-z-secondary">
              <Info class="size-4 shrink-0" />
              <span class="min-w-0 text-z-xs font-heavy">{{ t('appearance.preview.components.overlayHelp') }}</span>
            </div>
          </div>
        </template>
      </ZCard>
    </section>
  </div>
</template>
