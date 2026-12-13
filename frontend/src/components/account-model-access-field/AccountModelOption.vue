<script setup lang="ts">
import type { DaybreakTier } from '@/api'
import { ZCheckbox, ZPopover } from '@codex-proxy/ui'
import { computed, shallowRef, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import DaybreakFlags from '@/components/daybreak-flags/index.vue'

const props = defineProps<{
  label: string
  daybreak?: DaybreakTier[]
  disabled?: boolean
}>()

const selected = defineModel<boolean>({ required: true })
const labelText = useTemplateRef<HTMLSpanElement>('labelText')
const { t } = useI18n({ useScope: 'global' })
const accessibleLabel = computed(() => [
  props.label,
  ...(props.daybreak ?? []).map(tier => t(`accounts.daybreak.${tier}`)),
].join(', '))
const open = shallowRef(false)

function updateOpen(nextOpen: boolean) {
  const text = labelText.value
  open.value = nextOpen && Boolean(text && text.scrollWidth > text.clientWidth)
}

function dismissTooltip(event: KeyboardEvent, close: () => void) {
  if (!open.value)
    return
  event.preventDefault()
  event.stopPropagation()
  close()
}
</script>

<template>
  <ZPopover :model-value="open" class="min-w-0 flex-1" trigger="hover" placement="top" role="tooltip" :hover-delay="240" @update:model-value="updateOpen">
    <template #reference="{ close }">
      <ZCheckbox v-model="selected" class="min-h-11 min-w-0 flex-1 px-3 py-2.5" :label="label" :aria-label="accessibleLabel" :disabled="disabled" @keydown.esc="dismissTooltip($event, close)">
        <template #label>
          <span class="flex min-w-0 items-center gap-1.5">
            <span ref="labelText" class="truncate">{{ label }}</span>
            <DaybreakFlags v-if="daybreak?.length" :tiers="daybreak" />
          </span>
        </template>
      </ZCheckbox>
    </template>
    <div class="max-w-[min(24rem,calc(100vw-2rem))] px-3 py-2 text-z-sm wrap-anywhere">
      {{ label }}
    </div>
  </ZPopover>
</template>
