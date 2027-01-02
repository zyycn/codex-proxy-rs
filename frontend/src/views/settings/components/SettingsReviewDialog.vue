<script setup lang="ts">
import type { SettingsChange } from '../utils/settingsReview'
import { ZButton, ZDialog, ZScrollbar, ZSegmented } from '@codex-proxy/ui'
import { isEqual } from 'es-toolkit'
import { computed, reactive, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { settingLabel } from '../utils/settingFields'

const props = defineProps<{ changes: SettingsChange[], uncertain: boolean }>()
const emit = defineEmits<{ cancel: [], confirm: [choices: Record<string, string>] }>()
const { t } = useI18n({ useScope: 'global' })
const choices = reactive<Record<string, string>>({})
const open = shallowRef(true)
let confirmed = false

function apply() {
  confirmed = true
  open.value = false
}

function finish() {
  if (confirmed)
    emit('confirm', choices)
  else
    emit('cancel')
}

const ready = computed(() => props.changes.every(item => item.source !== 'conflict' || choices[item.path]))
const options = computed(() => [
  {
    label: t('settings.review.keepDraft'),
    value: 'draft',
  },
  {
    label: t('settings.review.useLatest'),
    value: 'latest',
  },
])
const columns = computed(() => ({
  original: t('settings.review.original'),
  draft: t('settings.review.draft'),
  latest: t('settings.review.latest'),
}))
const sources = computed(() => ({
  draft: t('settings.review.source.draft'),
  latest: t('settings.review.source.latest'),
  both: t('settings.review.source.both'),
  conflict: t('settings.review.source.conflict'),
}))

function display(item: SettingsChange, value: unknown) {
  if (value == null || value === '')
    return '—'
  if (typeof value === 'boolean')
    return t(value ? 'common.values.on' : 'common.values.off')
  if (Array.isArray(value)) {
    if (value.every(item => typeof item === 'string'))
      return value.join(', ') || '—'
    const original = item.original
    if (Array.isArray(original) && original.length === value.length) {
      const changed = value.flatMap((entry, index) => isEqual(entry, original[index])
        ? []
        : [index + 1])
      if (changed.length) {
        return t('settings.review.positions', {
          positions: changed.join(', '),
        })
      }
    }
    return t('settings.review.items', { count: value.length })
  }
  if (item.path === 'openaiRequestSettings.requestCountry' && typeof value === 'object' && 'mode' in value) {
    if ('country' in value && typeof value.country === 'string')
      return value.country
    return t(`settings.location.countryModes.${value.mode}`)
  }
  // 规则内容、身份配置等可能包含用户填写的敏感值，不在对比窗口展开。
  return typeof value === 'object'
    ? t('settings.review.configured')
    : String(value)
}
</script>

<template>
  <ZDialog v-model="open" width="42rem" :title="uncertain ? t('settings.review.unknown') : t('settings.review.changed')" :description="t('settings.review.description')" @closed="finish">
    <ZScrollbar max-height="min(26rem, 50dvh)">
      <div class="grid gap-4 pr-2">
        <div v-for="item in changes" :key="item.path" class="grid min-w-0 gap-2 text-z-sm">
          <div class="flex flex-wrap items-center justify-between gap-1">
            <span class="break-all font-emphasis">{{ settingLabel(item.path) }}</span>
            <span :class="item.source === 'conflict' ? 'text-z-warning-text' : 'text-z-text-secondary'">{{ sources[item.source] }}</span>
          </div>
          <dl class="m-0 grid grid-cols-3 gap-2 rounded-z bg-z-fill-quaternary p-3">
            <div v-for="(label, key) in columns" :key="key" class="min-w-0">
              <dt class="text-z-xs text-z-text-secondary">
                {{ label }}
              </dt>
              <dd class="m-0 mt-1 whitespace-pre-line break-all tabular-nums">
                {{ display(item, item[key]) }}
              </dd>
            </div>
          </dl>
          <ZSegmented v-if="item.source === 'conflict'" :model-value="choices[item.path] ?? ''" :options="options" :aria-label="settingLabel(item.path)" class="justify-self-end" @update:model-value="choices[item.path] = $event" />
        </div>
      </div>
    </ZScrollbar>
    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :disabled="!ready" @click="apply">
        {{ t('settings.review.apply') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
