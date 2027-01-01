<script setup lang="ts">
import type { AccountProxySummary } from '@/api'
import { ZIconButton, ZPopover } from '@codex-proxy/ui'
import { Ban, Globe } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { countryFlagUrl, countryName, proxyExitLocation, proxyExitUnavailableLabel } from '@/utils/proxyLocation'

const props = defineProps<{ proxy: AccountProxySummary | null, endpoint: string | null }>()
const { t } = useI18n({ useScope: 'global' })
const disabled = computed(() => props.proxy?.enabled === false)
const name = computed(() => props.proxy?.name.trim() || props.endpoint || t('accounts.proxy.deploymentDefault'))
const label = computed(() => disabled.value
  ? t('common.status.disabledName', { name: name.value })
  : name.value)
const location = computed(() => props.proxy && proxyExitLocation(props.proxy))
const flag = computed(() => location.value && countryFlagUrl(location.value.country))
const locationLabel = computed(() => {
  if (!location.value)
    return ''
  const { country, city, timezone } = location.value
  const region = countryName(country)
  return region === city
    ? `${region} · ${timezone}`
    : `${region} · ${city} · ${timezone}`
})
</script>

<template>
  <ZPopover :trigger="['hover', 'click']" placement="top" role="tooltip" :show-after="240">
    <template #reference="{ open, id }">
      <slot :id="id" name="reference" :open="open" :name-text="name" :label="label">
        <ZIconButton
          link size="small" class="size-7! cursor-help!"
          :aria-label="label" :aria-expanded="open" :aria-describedby="open ? id : undefined"
        >
          <Ban v-if="disabled" class="size-4 text-z-text-tertiary" aria-hidden="true" />
          <img v-else-if="flag" :src="flag" alt="" class="size-5" loading="lazy" decoding="async">
          <Globe v-else-if="proxy || endpoint" class="size-4.5 text-z-text-secondary" aria-hidden="true" />
          <span v-else class="text-z-xs text-z-text-quaternary" aria-hidden="true">—</span>
        </ZIconButton>
      </slot>
    </template>
    <div class="grid max-w-[min(20rem,calc(100vw-2rem))] gap-1 px-3 py-2 text-z-xs wrap-anywhere text-z-text-secondary">
      <strong class="text-z-sm text-z-text">{{ label }}</strong>
      <span v-if="proxy?.requestsBlocked">{{ t('accounts.proxy.requestsBlocked') }}</span>
      <span v-else-if="disabled">{{ t('accounts.proxy.deploymentDefault') }}</span>
      <span v-else-if="location">{{ locationLabel }}</span>
      <span v-else-if="proxy?.lastTestSuccess === null">{{ t('proxies.page.notTested') }}</span>
      <span v-else-if="proxy">{{ proxyExitUnavailableLabel(proxy) }}</span>
      <span v-else-if="!endpoint">{{ t('accounts.proxy.deploymentDefaultHelp') }}</span>
      <span v-if="endpoint && endpoint !== name" class="font-mono">{{ endpoint }}</span>
      <template v-if="proxy?.enabled && proxy.lastTestSuccess">
        <span v-if="proxy.exitIpv4" class="font-mono">IPv4 · {{ proxy.exitIpv4 }}</span>
        <span v-if="proxy.exitIpv6" class="font-mono">IPv6 · {{ proxy.exitIpv6 }}</span>
      </template>
    </div>
  </ZPopover>
</template>
