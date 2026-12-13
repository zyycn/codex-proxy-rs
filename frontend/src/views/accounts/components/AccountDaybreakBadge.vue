<script setup lang="ts">
import type { Account } from '@/api'
import { ZPopover, ZScrollbar } from '@codex-proxy/ui'
import { computed } from 'vue'

const props = defineProps<{ models: NonNullable<Account['daybreakModels']> }>()

const tiers = computed(() => [
  { label: 'Daybreak Red', models: props.models.red, tone: 'bg-z-red-container text-z-red-on-container' },
  { label: 'Daybreak Blue', models: props.models.blue, tone: 'bg-z-blue-container text-z-blue-on-container' },
].filter(tier => tier.models?.length))
</script>

<template>
  <ZPopover v-if="tiers[0]" placement="bottom" role="dialog">
    <template #reference="{ id, open }">
      <button
        type="button"
        class="cursor-pointer rounded-md px-1.5 py-0.5 text-[11px] leading-4 font-bold whitespace-nowrap outline-none hover:brightness-95 focus-visible:ring-2 focus-visible:ring-z-control-outline max-sm:max-w-16 max-sm:whitespace-normal"
        :class="tiers[0].tone"
        aria-haspopup="dialog"
        :aria-expanded="open"
        :aria-controls="open ? id : undefined"
      >
        {{ tiers[0].label }}
      </button>
    </template>
    <ZScrollbar max-height="min(240px, calc(100dvh - 2rem))">
      <div class="grid max-w-[min(22rem,calc(100vw-1rem))] gap-3 px-3 py-2.5 text-z-xs select-text">
        <div v-for="tier in tiers" :key="tier.label">
          <span class="rounded-md px-1.5 py-0.5 font-bold" :class="tier.tone">{{ tier.label }}</span>
          <ul class="mt-1 font-mono leading-5 text-z-text-secondary wrap-anywhere">
            <li v-for="model in tier.models" :key="model">
              {{ model }}
            </li>
          </ul>
        </div>
      </div>
    </ZScrollbar>
  </ZPopover>
</template>
