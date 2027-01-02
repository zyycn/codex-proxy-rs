<script setup lang="ts">
import type { SettingsChange } from '../utils/settingsReview'
import { ZButton, ZDialog, ZSegmented, ZTag } from '@codex-proxy/ui'
import { Check } from '@lucide/vue'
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
const versions = computed(() => [
  {
    key: 'original',
    label: t('settings.review.original'),
  },
  {
    key: 'draft',
    label: t('settings.review.draft'),
  },
  {
    key: 'latest',
    label: t('settings.review.latest'),
  },
] as const)
const fields = computed(() => props.changes.map(item => ({
  path: item.path,
  label: settingLabel(item.path),
  source: item.source,
  rows: versions.value.map(version => ({
    ...version,
    value: display(item, item[version.key]),
  })),
})))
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
      return value.length ? value : '—'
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
  <ZDialog
    v-model="open"
    width="42rem"
    :title="uncertain ? t('settings.review.unknown') : t('settings.review.changed')"
    :description="t('settings.review.description')"
    @closed="finish"
  >
    <div class="@container grid gap-5">
      <section v-for="field in fields" :key="field.path" class="grid min-w-0 gap-2.5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <h3 class="m-0 text-z font-emphasis wrap-anywhere">
            {{ field.label }}
          </h3>
          <template v-if="field.source === 'conflict'">
            <span v-if="!choices[field.path]" class="inline-flex items-center gap-1.5 text-z-sm text-z-warning-text">
              <span class="size-1.5 rounded-full bg-z-warning" />
              {{ sources.conflict }}
            </span>
            <ZSegmented
              :model-value="choices[field.path] ?? ''"
              :options="options"
              :aria-label="field.label"
              size="small"
              class="w-full @sm:ml-auto @sm:w-auto"
              @update:model-value="choices[field.path] = $event"
            />
          </template>
          <span v-else class="inline-flex items-center gap-1.5 text-z-sm text-z-text-secondary">
            <Check class="size-3.5 text-z-success-text" aria-hidden="true" />
            {{ sources[field.source] }}
          </span>
        </div>
        <dl class="m-0 grid grid-cols-[max-content_minmax(0,1fr)] gap-x-4 rounded-z bg-z-fill-quaternary p-1.5 text-z-sm">
          <div
            v-for="row in field.rows"
            :key="row.key"
            class="col-span-full grid grid-cols-subgrid items-start rounded-z-sm px-2.5 py-1.5"
            :class="(choices[field.path] ?? field.source) === row.key ? 'bg-z-bg-container text-z-primary-text' : 'text-z-text-secondary'"
          >
            <dt class="leading-6 font-emphasis">
              {{ row.label }}
            </dt>
            <dd v-if="Array.isArray(row.value)" class="m-0 flex min-w-0 flex-wrap gap-1.5">
              <ZTag v-for="(entry, index) in row.value" :key="index" class="whitespace-pre-line">
                {{ entry }}
              </ZTag>
            </dd>
            <dd v-else class="m-0 leading-6 whitespace-pre-line text-z-text tabular-nums wrap-anywhere">
              {{ row.value }}
            </dd>
          </div>
        </dl>
      </section>
    </div>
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
