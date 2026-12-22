<script setup lang="ts">
import type { AccountGroupRef } from '@/api'

import { ZCheckbox, ZCheckboxGroup } from '@codex-proxy/ui'

import { useI18n } from 'vue-i18n'

withDefaults(
  defineProps<{
    groups: AccountGroupRef[]
    loading?: boolean
    disabled?: boolean
  }>(),
  {
    loading: false,
    disabled: false,
  },
)

const { t } = useI18n({ useScope: 'global' })

const selectedGroupIds = defineModel<string[]>({ required: true })
</script>

<template>
  <ZCheckboxGroup v-if="groups.length > 0" v-model="selectedGroupIds" :disabled="disabled || loading">
    <div class="grid w-full gap-2 sm:grid-cols-2">
      <div
        v-for="group in groups"
        :key="group.id"
        class="flex min-h-11 items-center justify-between gap-3 rounded-z bg-z-fill-quaternary px-3.5 py-2.5"
      >
        <span class="flex min-w-0 items-center gap-2.5">
          <span class="size-3.5 shrink-0 rounded-sm" :style="{ backgroundColor: group.color }" />
          <ZCheckbox :value="group.id" :label="group.name" />
        </span>
        <span v-if="!group.enabled" class="shrink-0 text-z-xs font-emphasis text-z-text-quaternary"> {{ t('common.status.disabled') }} </span>
      </div>
    </div>
  </ZCheckboxGroup>
  <p v-else class="m-0 rounded-z bg-z-fill-quaternary px-3.5 py-3 text-z-sm font-emphasis text-z-text-secondary">
    {{ loading ? t('groups.selector.loading') : t('groups.selector.empty') }}
  </p>
</template>
