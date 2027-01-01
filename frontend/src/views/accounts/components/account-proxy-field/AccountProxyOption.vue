<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui/select'
import type { OutboundProxyRecord, OutboundProxyTest } from '@/api'
import { ZTag, ZTooltip } from '@codex-proxy/ui'
import { Ban } from '@lucide/vue'
import { computed, shallowRef } from 'vue'
import { useI18n } from 'vue-i18n'
import DisabledProxyPopover from '@/components/DisabledProxyPopover.vue'
import { countryFlagUrl, countryName, proxyExitLocation } from '@/utils/proxyLocation'
import AccountProxyTestBadge from './AccountProxyTestBadge.vue'

export interface ProxyOption extends SelectOption {
  proxy?: OutboundProxyRecord
}

const props = defineProps<{
  option: ProxyOption
  result?: OutboundProxyTest | null
  inOption?: boolean
  disabled?: boolean
}>()
const { t } = useI18n({ useScope: 'global' })
const disabledProxy = computed(() => props.option.proxy?.enabled === false
  ? props.option.proxy
  : undefined)
const displayName = computed(() => disabledProxy.value
  ? disabledProxy.value.name.trim() || disabledProxy.value.endpoint
  : props.option.label)
const muted = computed(() => props.disabled || props.option.disabled)
const country = computed(() => props.option.proxy && proxyExitLocation(props.option.proxy)?.country)
const flag = computed(() => country.value && countryFlagUrl(country.value))
const countLabel = computed(() => t('accounts.proxy.boundAccounts', { count: props.option.proxy?.accountCount }))
const countAnchor = shallowRef<HTMLElement>()

// 浮层与数字分开挂载，避免浮层截获下拉项的选择点击
function showCount(event: Event) {
  countAnchor.value = event.currentTarget as HTMLElement
}
</script>

<template>
  <span class="@container flex min-w-0 flex-1 items-center gap-2">
    <img v-if="country && flag" :src="flag" :alt="countryName(country)" class="size-4.5 shrink-0" loading="lazy" decoding="async">
    <span class="flex min-w-0 flex-1 items-center gap-1 @max-xs:flex-col @max-xs:items-stretch @max-xs:gap-0.5">
      <span class="flex min-w-0 items-center gap-1" :class="{ '@xs:max-w-1/2 @xs:shrink-0': option.description }">
        <span class="min-w-0 truncate">{{ displayName }}</span>
        <template v-if="disabledProxy">
          <template v-if="inOption">
            <Ban class="size-3.5 shrink-0" aria-hidden="true" />
            <span class="sr-only">{{ t('common.status.disabled') }}</span>
          </template>
          <DisabledProxyPopover
            v-else variant="badge" class="pointer-events-auto shrink-0" :name="displayName"
            :requests-blocked="disabledProxy.disabledPolicy === 'pause_accounts'"
          />
        </template>
      </span>
      <span v-if="option.description" class="min-w-0 truncate font-normal @max-xs:text-z-xs" :class="muted ? 'text-z-text-disabled' : 'text-z-text-tertiary'">
        {{ option.description }}
      </span>
    </span>
    <span v-if="option.proxy || result?.success" class="flex shrink-0 items-center gap-2 @max-xs:flex-col @max-xs:items-end @max-xs:gap-0">
      <component
        :is="inOption ? 'span' : 'button'" v-if="option.proxy"
        :type="inOption ? undefined : 'button'" :disabled="!inOption && disabled"
        class="pointer-events-auto inline-flex rounded-z border-0 bg-transparent p-0 focus-visible:outline-2 focus-visible:outline-z-control-outline"
        :class="inOption ? 'cursor-inherit' : 'cursor-help'"
        @pointerenter="$event.pointerType !== 'touch' && showCount($event)" @pointerleave="countAnchor = undefined"
        @focus="showCount" @blur="countAnchor = undefined" @click="!inOption && showCount($event)"
      >
        <ZTag
          size="small" :disabled="muted" class="min-w-5! justify-center tabular-nums @max-xs:min-h-4! @max-xs:py-0!"
          :class="{ 'bg-z-purple-container-strong! text-z-purple-on-container!': !muted }"
        >
          <span class="sr-only">{{ countLabel }}</span>
          <span aria-hidden="true">{{ option.proxy.accountCount }}</span>
        </ZTag>
      </component>
      <ZTooltip
        v-if="countAnchor" visible virtual-triggering :trigger="[]" :virtual-ref="countAnchor" placement="top" effect="light" :offset="6"
        :content="countLabel" popper-class="px-3! py-2!" @update:visible="!$event && (countAnchor = undefined)"
      />
      <AccountProxyTestBadge class="pointer-events-auto" :result="result" :in-option="inOption" />
    </span>
  </span>
</template>
