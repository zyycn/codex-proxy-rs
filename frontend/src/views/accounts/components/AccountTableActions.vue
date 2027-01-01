<script setup lang="ts">
import type { Account } from '@/api'

import { ZIconButton, ZMenuItem } from '@codex-proxy/ui'

import { Download, KeyRound, Pencil, Power, RefreshCw, RotateCcw, Trash2, Wifi } from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import RowActionMenu from '@/components/RowActionMenu.vue'
import AccountActionMenuItem from './AccountActionMenuItem.vue'

const props = defineProps<{
  account: Account
  deleting: boolean
  downloadingCatalog: boolean
  recovering: boolean
  refreshing: boolean
  testing: boolean
  togglingScheduling: boolean
}>()

const emit = defineEmits<{
  edit: [account: Account]
  delete: [account: Account]
  recover: [account: Account]
  test: [account: Account]
  refresh: [accountId: string]
  reauthorize: [account: Account]
  downloadModelCatalog: [account: Account]
  toggleScheduling: [account: Account]
}>()

const { t } = useI18n({ useScope: 'global' })
const requestsBlocked = computed(() => props.account.outboundProxySummary?.requestsBlocked)
const schedulingDisabledReason = computed(() => requestsBlocked.value
  ? t('accounts.actions.proxySchedulingBlocked')
  : undefined)
</script>

<template>
  <div class="table-actions @max-[22rem]/table:gap-0">
    <ZIconButton
      text
      size="small"
      :aria-label="t('accounts.editor.title')"
      :disabled="togglingScheduling"
      @click.stop="emit('edit', account)"
    >
      <Pencil class="size-3.5" :class="!togglingScheduling && 'text-z-link'" />
    </ZIconButton>

    <ZIconButton
      text
      size="small"
      :aria-label="t('accounts.actions.deleteAccount')"
      :disabled="deleting || togglingScheduling"
      @click.stop="emit('delete', account)"
    >
      <Trash2 class="size-3.5" :class="!deleting && !togglingScheduling && 'text-z-error'" />
    </ZIconButton>

    <RowActionMenu :label="t('accounts.actions.moreActions')" menu-class="w-40 p-1.5">
      <ZMenuItem
        :loading="testing"
        :disabled="testing || requestsBlocked"
        @click.stop="emit('test', account)"
      >
        <template #icon>
          <Wifi class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('accounts.connectionTest.title') }}
      </ZMenuItem>
      <AccountActionMenuItem :disabled="togglingScheduling" :disabled-reason="schedulingDisabledReason" @click="emit('toggleScheduling', account)">
        <template #icon>
          <Power class="size-3.5" :class="!togglingScheduling && !requestsBlocked && 'text-z-text-quaternary'" />
        </template>
        {{ account.enabled ? t('accounts.actions.disableScheduling') : t('accounts.actions.enableScheduling') }}
      </AccountActionMenuItem>
      <ZMenuItem
        v-if="account.capabilities.credentialRefresh"
        :loading="refreshing"
        :disabled="refreshing || requestsBlocked"
        @click.stop="emit('refresh', account.id)"
      >
        <template #loading>
          <RefreshCw class="size-3.5 animate-spin text-z-text-quaternary motion-reduce:animate-none" />
        </template>
        <template #icon>
          <RefreshCw class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('accounts.actions.refreshToken') }}
      </ZMenuItem>
      <ZMenuItem v-if="account.capabilities.reauthorize" :disabled="requestsBlocked" @click.stop="emit('reauthorize', account)">
        <template #icon>
          <KeyRound class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('accounts.actions.reauthorize') }}
      </ZMenuItem>
      <ZMenuItem
        v-if="account.capabilities.modelCatalogDownload"
        :loading="downloadingCatalog"
        :disabled="downloadingCatalog"
        @click.stop="emit('downloadModelCatalog', account)"
      >
        <template #loading>
          <RefreshCw class="size-3.5 animate-spin text-z-text-quaternary motion-reduce:animate-none" />
        </template>
        <template #icon>
          <Download class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('accounts.actions.downloadModelCatalog') }}
      </ZMenuItem>
      <AccountActionMenuItem
        :loading="recovering"
        :disabled-reason="account.enabled ? undefined : schedulingDisabledReason"
        @click="emit('recover', account)"
      >
        <template #icon>
          <RotateCcw class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('accounts.actions.restoreState') }}
      </AccountActionMenuItem>
    </RowActionMenu>
  </div>
</template>
