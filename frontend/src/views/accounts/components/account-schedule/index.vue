<script setup lang="ts">
import type { Shift } from './model'
import type { ShiftEdit } from './useScheduleDraft'
import type { AccountSchedulePolicy } from '@/api'
import { ZButton, ZConfirmDialog, ZDialog, ZEmpty, ZIconButton, ZInput, ZPagination, ZPopover, ZSegmented, ZSelect, ZSkeleton, ZSwitch } from '@codex-proxy/ui'
import { CircleAlert, Plus, Search, Settings2 } from '@lucide/vue'
import { useConfirmDialog, useEventListener, useIntervalFn, useTimestamp } from '@vueuse/core'
import { computed, nextTick, onScopeDispose, ref, shallowRef, useTemplateRef, watch } from 'vue'
import { onBeforeRouteLeave } from 'vue-router'
import { locale, t } from '@/i18n'
import { notification } from '@/plugins/notification'
import { coverage, DAY, duration, hm, intervalLabel, occurrences } from './intervals'
import PolicyDialog from './PolicyDialog.vue'
import ShiftConflictDialog from './ShiftConflictDialog.vue'
import ShiftEditor from './ShiftEditor.vue'
import Timeline from './Timeline.vue'
import { useAccountPages } from './useAccountPages'
import { useScheduleCoverage } from './useScheduleCoverage'

import { useScheduleDraft } from './useScheduleDraft'

const emit = defineEmits<{ saved: [] }>()
const dialog = useTemplateRef('dialog')
const scheduleOpen = defineModel<boolean>({ required: true })
const { groups, targets, summary, clock, summaryMinute, pageVersion, loadPage, policy, rulesByAccount, dirty, saving, save, prepareShifts, applyShifts, removeShift, removeTarget, clearSchedule } = useScheduleDraft()

const discard = useConfirmDialog()
let pendingClose: Promise<boolean> | undefined
function beforeClose() {
  if (saving.value)
    return false
  if (!dirty.value)
    return true
  pendingClose ??= discard.reveal().then(answer => !answer.isCanceled).finally(() => {
    pendingClose = undefined
  })
  return pendingClose
}
onBeforeRouteLeave(beforeClose)
onScopeDispose(discard.cancel)
useEventListener(() => dirty.value ? window : undefined, 'beforeunload', (event: BeforeUnloadEvent) => {
  event.preventDefault()
  event.returnValue = ''
})

const memberIds = computed(() => new Set(rulesByAccount.value.keys()))
const targetCount = computed(() => summary.value?.targetCount ?? 0)
const policyOpen = shallowRef(false)
const addingSchedule = shallowRef(false)
type Removal = { kind: 'account', id: string } | { kind: 'shift', shift: Shift } | { kind: 'all' }
const pending = shallowRef<Removal>()
const confirmOpen = computed({
  get: () => !!pending.value,
  set: (value) => {
    if (!value)
      pending.value = undefined
  },
})
const confirmation = computed(() => {
  const action = pending.value
  if (action?.kind === 'all') {
    return {
      title: t('accounts.schedule.clearAllTitle'),
      detail: t('accounts.schedule.clearAllDetail', { count: targetCount.value }),
      button: t('accounts.schedule.clearAll'),
    }
  }
  if (action?.kind === 'account') {
    const name = targets.get(action.id)?.name
    const count = rulesByAccount.value.get(action.id)?.length ?? 0
    return {
      title: t('accounts.schedule.removeTitle', { name }),
      detail: (count
        ? t('accounts.schedule.removeCount', { count })
        : '') + t('accounts.schedule.removeEffect'),
      button: t('accounts.schedule.removeTarget'),
    }
  }
  if (action?.kind === 'shift') {
    const shift = action.shift
    const name = targets.get(shift.account)?.name
    return {
      title: t('accounts.schedule.deleteTitle'),
      detail: name,
      time: duration(shift) === DAY
        ? t('accounts.schedule.fullDay')
        : t('accounts.schedule.dailyTime', {
            time: intervalLabel(shift),
          }),
      button: t('accounts.schedule.deleteShift'),
    }
  }
  return { title: '', detail: '', button: '' }
})
const group = shallowRef('')
const presets = [
  {
    label: t('accounts.schedule.allDay'),
    start: 0,
    end: DAY,
  },
  {
    label: t('accounts.schedule.daytime'),
    start: 360,
    end: 1080,
  },
  {
    label: t('accounts.schedule.overnight'),
    start: 1200,
    end: 1920,
  },
]
const view = shallowRef(presets[0]!)
const editor = ref<Shift>()
const pendingShift = shallowRef<Shift>()
const guideSections = computed(() => [
  {
    title: t('accounts.schedule.guide.unmanaged.title'),
    description: t('accounts.schedule.guide.unmanaged.description'),
  },
  {
    title: t('accounts.schedule.guide.enrolled.title'),
    description: t('accounts.schedule.guide.enrolled.description'),
  },
  {
    title: t('accounts.schedule.guide.offDuty.title'),
    description: t('accounts.schedule.guide.offDuty.description'),
  },
  {
    title: t('accounts.schedule.guide.quota.title'),
    description: t('accounts.schedule.guide.quota.description'),
  },
  {
    title: t('accounts.schedule.guide.disabled.title'),
    description: t('accounts.schedule.guide.disabled.description'),
  },
])
const detailsOpen = shallowRef(false)
watch(scheduleOpen, (open) => {
  if (!open)
    detailsOpen.value = false
})
const timestamp = useTimestamp({
  scheduler: tick => useIntervalFn(tick, 1000),
})
const now = computed(() => {
  const sample = clock.value
  if (!sample)
    return 0
  const elapsed = Math.max(0, timestamp.value - sample.minuteStartedAt)
  return (sample.minute + Math.floor(elapsed / 60_000)) % DAY
})
const clockExpired = computed(() => !!clock.value && timestamp.value >= clock.value.validUntil)
const { search, page, pageSize, total, items: pageRows, execute, loading, error, invalidate: cancelLoad } = useAccountPages(loadPage, () => 'roster', 20, () => group.value.slice('group:'.length))
watch(pageVersion, () => void execute())
// 时间轴可从全天覆盖直接读出当前人数；全池选号示例只在策略弹窗可见时对时
const plannedNow = computed(() => summary.value?.bands.find(band => band.start <= now.value && now.value < band.end)?.count ?? 0)
watch([policyOpen, now, clockExpired], ([open, minute, expired]) => {
  if ((expired || (open && summaryMinute.value !== minute)) && !saving.value && !loading.value && !error.value)
    void execute({ background: true })
})
const { bands, gaps, peak, gapDuration } = useScheduleCoverage(summary, view, total)
function applyPolicy(next: AccountSchedulePolicy) {
  policy.value = next
  policyOpen.value = false
}
const groupOptions = computed(() => [
  {
    label: t('accounts.schedule.allGroups'),
    value: '',
  },
  ...Array.from(groups.value.values()).map(a => ({ label: a.name, value: a.id })),
])
const presetOptions = presets.map(p => ({ label: p.label, value: p.label }))
function changePreset(value: string) {
  const preset = presets.find(p => p.label === value)
  if (preset)
    view.value = preset
}
function describeTime(minute: number) {
  return (minute >= DAY
    ? `${t('accounts.schedule.nextDay')} `
    : '') + hm(minute)
}
function createShift(accountId: string) {
  const first = targets.get(accountId)
  if (!first)
    return
  const day = { start: 0, end: DAY }
  const own = rulesByAccount.value.get(first.id) ?? []
  const available = coverage(occurrences(own, day), day).filter(b => b.count === 0)
  const gap = gaps.value.find(b => b.start < DAY && b.end <= DAY) ?? available.find(b => b.start >= 480) ?? available[0]
  const start = gap?.start ?? 540
  const end = gap
    ? Math.min(gap.end, start + 480)
    : 1020
  editor.value = {
    id: '',
    account: first.id,
    start,
    end: end === DAY
      ? 0
      : end,
  }
}
function closeEditor() {
  pendingShift.value = undefined
  editor.value = undefined
  addingSchedule.value = false
}
const overwrite = shallowRef<ShiftEdit>()
function targetNames() {
  return new Map(Array.from(targets.values()).map(({ id, kind, name }) => [
    id,
    kind === 'group'
      ? name
      : name.replace(/^([^@\s]+)@[^@\s]+$/, '$1'),
  ]))
}
function stageShifts(items: Shift[], enroll: string[] = []) {
  const edit = prepareShifts(items, enroll)
  if (!edit) {
    closeEditor()
    notification.warning({
      message: t('accounts.schedule.missing'),
    })
    return
  }
  if (edit.conflicts.length)
    overwrite.value = edit
  else confirmShifts(edit)
}
function confirmShifts(edit: ShiftEdit) {
  overwrite.value = undefined
  if (!applyShifts(edit)) {
    stageShifts(edit.items, edit.enroll)
    return
  }
  const { enroll } = edit
  if (enroll.length && group.value) {
    if (enroll.some(id => id !== group.value && !targets.get(id)?.groupIds.includes(group.value)))
      group.value = ''
  }
  closeEditor()
}
async function saveSchedule() {
  dialog.value?.focus()
  if (await save())
    emit('saved')
}
function confirmAction() {
  const action = pending.value
  if (!action)
    return
  if (action.kind === 'all') {
    clearSchedule()
    group.value = ''
    search.value = ''
  }
  else if (action.kind === 'account') {
    removeTarget(action.id)
  }
  else {
    removeShift(action.shift)
    editor.value = undefined
  }
  pending.value = undefined
  // 移出行或删除班次时，发起操作的按钮也会消失
  void nextTick(() => dialog.value?.focus())
}
</script>

<template>
  <ZDialog ref="dialog" v-model="scheduleOpen" draggable :title="t('accounts.schedule.title')" width="84rem" destroy-on-close :before-close="beforeClose" @close="cancelLoad({ resetLoading: false })">
    <template #description>
      <span v-if="loading || policy" class="grid w-fit max-w-full grid-cols-1 gap-x-4 gap-y-1 text-z-xs leading-4 font-normal min-[400px]:grid-cols-2 sm:grid-cols-[repeat(3,auto)] *:whitespace-nowrap [&_b]:font-emphasis [&_b]:text-z-text [&_b]:tabular-nums">
        <template v-if="loading && !policy">
          <span v-for="width in ['w-20', 'w-16', 'w-18']" :key="width" class="flex h-4 items-center">
            <ZSkeleton shape="text" :class="width" />
          </span>
        </template>
        <template v-else>
          <span>{{ t('accounts.schedule.plannedNow') }} <b>{{ plannedNow }} / {{ summary?.visible ?? 0 }}</b></span>
          <span>{{ t('accounts.schedule.peak') }} <b>{{ peak }} {{ t('accounts.schedule.unit') }}</b></span>
          <span>{{ t('accounts.schedule.gaps') }} <b>{{ gapDuration }} {{ t('accounts.schedule.minutes') }}</b></span>
        </template>
      </span>
    </template>
    <section class="flex h-[min(65dvh,42rem)] min-h-0 flex-col" :inert="saving" :aria-busy="loading || saving" :aria-label="t('accounts.schedule.timeline')">
      <div v-if="loading && !policy" class="flex min-h-0 flex-1 flex-col gap-3" role="status" :aria-label="t('common.status.loading')">
        <div class="flex flex-wrap justify-between gap-2">
          <ZSkeleton class="h-8 w-64 max-w-full rounded-z-sm" />
          <ZSkeleton class="h-8 w-44 rounded-z-sm" />
        </div>
        <ZSkeleton class="h-10 w-full rounded-z-sm" />
        <div class="min-h-0 flex-1 overflow-hidden">
          <div v-for="i in 8" :key="i" class="grid h-17 grid-cols-[minmax(5rem,9rem)_1fr] items-center gap-6" aria-hidden="true">
            <ZSkeleton shape="text" class="w-3/4" />
            <ZSkeleton class="h-6 w-2/5 rounded-z-sm" :class="i % 2 ? 'ml-[15%]' : 'ml-[40%]'" />
          </div>
        </div>
        <ZSkeleton class="h-6 w-full" />
        <ZSkeleton class="h-8 w-48 max-w-full self-end" />
      </div>
      <ZEmpty v-else-if="error" class="flex-1 content-center" surface="none" :title="error">
        <template #action>
          <ZButton size="small" @click="execute()">
            {{ t('common.actions.refresh') }}
          </ZButton>
        </template>
      </ZEmpty>
      <template v-else-if="policy">
        <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 pb-3">
          <div class="flex flex-wrap items-center gap-2 max-[760px]:w-full" role="group" :aria-label="t('accounts.schedule.filters')">
            <ZInput v-model="search" size="small" clearable class="w-40 max-[760px]:flex-[1_1_8rem]" :aria-label="t('accounts.schedule.searchSchedule')" :placeholder="t('accounts.schedule.search')">
              <template #prefix>
                <Search :size="14" />
              </template>
            </ZInput>
            <ZSelect v-model="group" class="w-29" :aria-label="t('accounts.schedule.filterGroups')" :options="groupOptions" size="small" />
            <ZSegmented :model-value="view.label" :aria-label="t('accounts.schedule.range')" :options="presetOptions" size="small" @update:model-value="changePreset" />
          </div>
          <div class="ml-auto flex flex-wrap items-center justify-end gap-2" role="group" :aria-label="t('accounts.schedule.actions')">
            <ZPopover v-model="detailsOpen" trigger="hover-click" placement="bottom-start" role="tooltip" :hover-delay="240">
              <template #reference="{ id }">
                <ZIconButton
                  size="small" variant="link" :aria-label="t('accounts.schedule.help')" :aria-expanded="detailsOpen" :aria-describedby="detailsOpen ? id : undefined"
                  @keydown.esc="(event: KeyboardEvent) => { if (detailsOpen) { event.preventDefault(); event.stopPropagation(); detailsOpen = false } }"
                >
                  <CircleAlert :size="16" aria-hidden="true" />
                </ZIconButton>
              </template>
              <div class="grid max-h-[min(32rem,65dvh)] w-104 max-w-[calc(100vw-2rem)] gap-3 overflow-y-auto overscroll-contain p-4 text-z-xs leading-relaxed">
                <p class="m-0 text-z-text-secondary">
                  {{ t('accounts.schedule.guide.intro') }}
                </p>
                <dl class="m-0 grid gap-2">
                  <div v-for="section in guideSections" :key="section.title">
                    <dt class="font-emphasis">
                      {{ section.title }}
                    </dt>
                    <dd class="m-0 text-z-text-secondary">
                      {{ section.description }}
                    </dd>
                  </div>
                </dl>
                <div v-if="total">
                  <b>{{ t('accounts.schedule.viewGaps') }}</b>
                  <p class="m-0 text-z-text-secondary">
                    {{ gaps.length ? gaps.map(g => `${describeTime(g.start)} – ${describeTime(g.end)}`).join('、') : t('accounts.schedule.noGaps') }}
                  </p>
                  <p v-if="gaps.length" class="m-0 text-z-text-secondary">
                    {{ t('accounts.schedule.gapHelp') }}
                  </p>
                </div>
              </div>
            </ZPopover>
            <ZSwitch
              class="h-z-control-sm shrink-0"
              size="default" inline-prompt :width="locale === 'en' ? 92 : 86"
              :model-value="policy.enabled"
              :aria-label="t('accounts.schedule.enable')"
              :active-text="t('accounts.schedule.enable')"
              :inactive-text="t('accounts.schedule.disable')"
              @update:model-value="policy = { ...policy, enabled: $event }"
            />
            <ZButton size="small" type="danger" variant="plain" :disabled="!targetCount || loading" @click="pending = { kind: 'all' }">
              {{ t('accounts.schedule.clearAll') }}
            </ZButton>
            <ZButton size="small" variant="plain" @click="policyOpen = true">
              <Settings2 :size="15" />{{ t('accounts.schedule.policy') }}
            </ZButton>
            <ZButton size="small" variant="plain" @click="addingSchedule = true">
              <Plus :size="15" />{{ t('accounts.schedule.addSchedule') }}
            </ZButton>
            <ZButton size="small" type="primary" :loading="saving" :disabled="!dirty" @click="saveSchedule">
              {{ t('common.actions.save') }}
            </ZButton>
          </div>
        </div>
        <Timeline v-if="loading || total" :key="`${page}:${pageSize}`" :loading="loading" :rules-by-account="rulesByAccount" :rows="pageRows" :bands="bands" :view="view" :pending-shift="pendingShift" @edit="editor = $event" @change="stageShifts([$event])" @create="createShift" @remove-account="pending = { kind: 'account', id: $event }" />
        <ZEmpty v-else class="flex-1 content-center" surface="none" :title="search.trim() ? t('accounts.schedule.noMatch') : targetCount ? t('accounts.schedule.emptyGroup') : t('accounts.schedule.empty')">
          <template v-if="search.trim() || targetCount" #action>
            <ZButton v-if="search.trim()" size="small" @click="search = ''">
              {{ t('accounts.schedule.clear') }}
            </ZButton>
            <ZButton v-else size="small" @click="group = ''">
              {{ t('accounts.schedule.viewAll') }}
            </ZButton>
          </template>
        </ZEmpty>
        <ZPagination v-if="total > 10" :current-page="page" :page-size="pageSize" :total="total" :page-sizes="[10, 20, 50]" @current-change="execute({ page: $event })" @size-change="execute({ page: 1, pageSize: $event })" />
      </template>
    </section>
  </ZDialog>
  <PolicyDialog v-if="policyOpen && policy && summary" :policy="policy" :summary="summary" @close="policyOpen = false" @apply="applyPolicy" />
  <ShiftEditor v-if="addingSchedule || editor" :rule="editor" :rules-by-account="rulesByAccount" :load-page="loadPage" :member-ids="memberIds" @preview="pendingShift = $event" @close="closeEditor" @apply="stageShifts" @remove="pending = { kind: 'shift', shift: $event }" />
  <ShiftConflictDialog v-if="overwrite" :conflicts="overwrite.conflicts" :incoming="overwrite.items" :names="overwrite.items.length > 1 ? targetNames() : undefined" @close="overwrite = undefined" @confirm="confirmShifts(overwrite)" />
  <ZConfirmDialog v-if="pending" v-model="confirmOpen" :title="confirmation.title" :confirm-text="confirmation.button" :cancel-text="t('accounts.schedule.cancel')" destructive @confirm="confirmAction">
    <div v-if="confirmation.time" class="grid gap-1">
      <strong class="text-z-base font-semibold text-z-text tabular-nums">{{ confirmation.time }}</strong>
      <span class="text-z-sm font-normal wrap-anywhere text-z-text-secondary">{{ confirmation.detail }}</span>
    </div>
    <template v-else>
      {{ confirmation.detail }}
    </template>
  </ZConfirmDialog>
  <ZConfirmDialog
    :model-value="discard.isRevealed.value" :title="t('accounts.schedule.discardTitle')" :description="t('accounts.schedule.discardDescription')"
    :cancel-text="t('accounts.schedule.keepEditing')" :confirm-text="t('accounts.schedule.discard')" destructive
    @confirm="discard.confirm()" @update:model-value="!$event && discard.cancel()"
  />
</template>
