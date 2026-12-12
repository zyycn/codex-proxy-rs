<script setup lang="ts">
import { ZEmpty, ZSelect } from '@codex-proxy/ui'
import { LoaderCircle } from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

const props = withDefaults(defineProps<{
  kind: 'keys' | 'groups'
  options: { id: string, label: string, disabled: boolean }[]
  loading: boolean
  error: string
  disabled?: boolean
  maxCollapseTags?: number
}>(), { maxCollapseTags: 1 })

const { t } = useI18n({ useScope: 'global' })
const selected = defineModel<string[]>({ required: true })
const label = computed(() => props.kind === 'keys'
  ? t('plugins.bindings.clientKey')
  : t('plugins.bindings.accountGrouping'))
const choices = computed(() => {
  if (props.loading || props.error)
    return []
  const known = new Set(props.options.map(option => option.id))
  const unavailable = selected.value.filter(id => !known.has(id)).map(id => ({
    id,
    label: t('plugins.resources.unavailable', { id }),
    disabled: true,
  }))
  return [
    ...unavailable,
    ...props.options,
  ].map(option => ({
    value: option.id,
    label: option.label,
    description: option.disabled
      ? t('common.status.unavailable')
      : undefined,
    // 已失效的绑定仍可取消，不能重新选入。
    disabled: option.disabled && !selected.value.includes(option.id),
  }))
})
</script>

<template>
  <ZSelect
    v-model="selected"
    :options="choices"
    multiple
    collapse-tags
    collapse-tags-tooltip
    :max-collapse-tags="maxCollapseTags"
    :filterable="choices.length > 6"
    :loading="loading"
    :disabled="disabled || Boolean(error)"
    :aria-label="t('plugins.resources.multipleSelectionsAllowed', { label })"
    :placeholder="t('plugins.resources.unlimitedPlaceholder')"
    class="w-full min-w-0"
  >
    <template #empty="{ search }">
      <ZEmpty v-if="loading" :title="t('plugins.resources.loading')" size="small" surface="none" role="status">
        <template #icon>
          <LoaderCircle :size="18" class="animate-spin text-z-text-quaternary motion-reduce:animate-none" />
        </template>
      </ZEmpty>
      <ZEmpty
        v-else-if="!error"
        :title="search ? t('plugins.resources.noMatches') : t('plugins.resources.no', { label })"
        :description="search ? undefined : t('plugins.resources.createOneInFirst', { value: kind === 'keys' ? t('navigation.apiKeys') : t('navigation.groups') })"
        size="small"
        surface="none"
        role="status"
      />
    </template>
  </ZSelect>
</template>
