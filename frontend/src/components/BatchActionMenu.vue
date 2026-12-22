<script setup lang="ts">
import { ZDropdown, ZIconButton } from '@codex-proxy/ui'
import { MoreHorizontal } from '@lucide/vue'
import { useI18n } from 'vue-i18n'
import SelectionBadge from './SelectionBadge.vue'

defineProps<{ count: number }>()
const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <ZDropdown v-if="count > 0" class="-mt-2 me-2 pt-2" placement="bottom-end" menu-class="w-max min-w-26 p-1.5">
    <template #reference="{ trigger }">
      <SelectionBadge v-slot="{ descriptionId }" :count="count">
        <ZIconButton
          v-bind="trigger"
          plain
          :aria-label="t('common.batch.actions')"
          :aria-describedby="descriptionId"
          :pressed="trigger['aria-expanded']"
        >
          <MoreHorizontal class="size-4.5" aria-hidden="true" />
        </ZIconButton>
      </SelectionBadge>
    </template>
    <slot />
  </ZDropdown>
</template>
