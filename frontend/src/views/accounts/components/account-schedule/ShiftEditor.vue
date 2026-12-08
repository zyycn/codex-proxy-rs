<script setup lang="ts">
import type { SchedulePageLoader, Shift } from './model'
import { ZButton, ZDialog, ZSegmented, ZSwitch } from '@codex-proxy/ui'
import { computed, ref, watch } from 'vue'
import { locale, t } from '@/i18n'
import AccountChecklist from './AccountChecklist.vue'
import { DAY, duration, hm, parseTime } from './intervals'
import ShiftTimeField from './ShiftTimeField.vue'

const props = defineProps<{ rule?: Shift, rulesByAccount: ReadonlyMap<string, Shift[]>, loadPage: SchedulePageLoader, memberIds: ReadonlySet<string> }>()
const emit = defineEmits<{ close: [], apply: [rules: Shift[], enroll: string[]], remove: [rule: Shift], preview: [rule?: Shift] }>()
const open = computed({
  get: () => true,
  set: (value) => {
    if (!value)
      emit('close')
  },
})
const mode = ref('shift')
const modes = [
  {
    value: 'shift',
    label: t('accounts.schedule.setShift'),
  },
  {
    value: 'defer',
    label: t('accounts.schedule.defer'),
  },
]
const deferred = computed(() => mode.value === 'defer')
const fullDay = ref(!!props.rule && duration(props.rule) === DAY)
const selected = ref(props.rule
  ? [props.rule.account]
  : [])
const start = ref(props.rule && !fullDay.value
  ? hm(props.rule.start)
  : '09:00')
const end = ref(props.rule && !fullDay.value
  ? hm(props.rule.end)
  : '17:00')
const drafts = computed<Shift[]>(() => deferred.value
  ? []
  : selected.value.map(account => ({
      id: props.rule?.id ?? '',
      account,
      start: fullDay.value
        ? 0
        : parseTime(start.value),
      end: fullDay.value
        ? 0
        : parseTime(end.value),
    })))
const error = computed(() => {
  if (deferred.value) {
    if (selected.value.some(id => props.rulesByAccount.get(id)?.length))
      return t('accounts.schedule.deferConflict')
    return selected.value.length && selected.value.every(id => props.memberIds.has(id))
      ? t('accounts.schedule.alreadyEmpty')
      : ''
  }
  if (!fullDay.value && start.value === end.value)
    return t('accounts.schedule.sameTime')
  return ''
})
const canSave = computed(() => !error.value && selected.value.length > 0)
if (props.rule?.id === '') {
  watch(() => canSave.value ? drafts.value[0] : undefined, rule => emit('preview', rule), { immediate: true })
}
function submit() {
  if (!canSave.value)
    return
  emit('apply', drafts.value, props.rule
    ? []
    : selected.value.filter(id => !props.memberIds.has(id)))
}
</script>

<template>
  <ZDialog
    v-model="open" draggable :title="!rule ? t('accounts.schedule.addSchedule') : rule.id ? t('accounts.schedule.editShift') : t('accounts.schedule.addShift')"
    :description="rule ? undefined : t('accounts.schedule.subtitle')" :width="rule ? '33rem' : '52rem'"
  >
    <div class="@container/editor">
      <div class="grid items-start gap-4 @min-[42rem]/editor:grid-cols-[minmax(0,1fr)_minmax(15rem,max-content)] @min-[42rem]/editor:gap-8">
        <AccountChecklist v-if="!rule" v-model="selected" :load-page="loadPage" :member-ids="memberIds" />
        <div class="grid min-w-0 gap-4">
          <div class="grid items-center gap-x-4 gap-y-2" :class="locale === 'en' ? '@min-[33rem]/editor:grid-cols-2' : '@min-[17rem]/editor:grid-cols-2'">
            <ZSegmented v-if="!rule" v-model="mode" :options="modes" size="small" :aria-label="t('accounts.schedule.mode')" />
            <ZSwitch
              v-model="fullDay" class="justify-self-start only:col-span-full only:justify-self-end" inline-prompt :width="locale === 'en' ? 112 : 80" :disabled="deferred"
              :aria-label="t('accounts.schedule.fullDay')"
              :active-text="t('accounts.schedule.fullDay')" :inactive-text="t('accounts.schedule.fullDay')"
            />
          </div>
          <div class="grid grid-cols-2 gap-3 @min-[42rem]/editor:grid-cols-1">
            <ShiftTimeField v-model="start" :label="t('accounts.schedule.start')" :disabled="deferred || fullDay" :display-time="fullDay && !deferred ? '00:00' : undefined" />
            <ShiftTimeField v-model="end" :label="t('accounts.schedule.end')" :disabled="deferred || fullDay" :display-time="fullDay && !deferred ? '00:00' : undefined" :next-day="!deferred && (fullDay || end < start)" />
          </div>
          <p v-if="error" class="m-0 text-xs text-z-error-text" role="status">
            {{ error }}
          </p>
        </div>
      </div>
    </div>
    <template #footer>
      <ZButton v-if="rule?.id" type="danger" variant="plain" class="mr-auto" @click="emit('remove', rule)">
        {{ t('accounts.schedule.deleteShift') }}
      </ZButton>
      <span v-else-if="!rule" class="mr-auto self-center text-z-xs text-z-text-secondary" role="status">{{ t('accounts.schedule.selected', { count: selected.length }) }}</span>
      <ZButton @click="emit('close')">
        {{ t('accounts.schedule.cancel') }}
      </ZButton>
      <ZButton type="primary" :disabled="!canSave" @click="submit">
        {{ t('common.actions.confirm') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
