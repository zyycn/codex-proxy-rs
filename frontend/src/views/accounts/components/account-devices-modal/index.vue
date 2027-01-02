<script setup lang="ts">
import type { Account } from '@/api'
import { ZButton, ZConfirmDialog, ZDialog, ZEmpty, ZIconButton, ZSkeleton, ZTag } from '@codex-proxy/ui'
import { LogOut, MonitorSmartphone, RefreshCw } from '@lucide/vue'
import { computed, toRef } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import { useAccountDevices } from './useAccountDevices'

const props = defineProps<{ account: Account }>()
const emit = defineEmits<{ signedOutAll: [] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const { devices, loading, error, busy, confirmAll, load, signOut } = useAccountDevices(
  toRef(() => props.account.id),
  open,
  () => emit('signedOutAll'),
)
const disabled = computed(() => busy.value || loading.value)
</script>

<template>
  <ZDialog
    v-model="open" :title="t('accounts.devices.title')" width="46rem"
    :description="error ? undefined : t('accounts.devices.description')"
    :before-close="() => !busy" :close-on-click-modal="!busy" :close-on-press-escape="!busy"
  >
    <div class="flex min-w-0 flex-col gap-4">
      <AccountIdentityCell :account="account" :schedule-duty="account.scheduleDuty" :daybreak="account.daybreak" show-notes show-plan />
      <div v-if="loading && !devices" role="status" :aria-label="t('accounts.devices.loading')" aria-busy="true" class="grid gap-3">
        <ZSkeleton v-for="index in 3" :key="index" class="h-24 w-full rounded-z-lg" />
      </div>
      <ZEmpty
        v-else-if="!devices?.devices.length" role="status" surface="none"
        :title="error ? t('accounts.devices.queryFailed') : t('accounts.devices.empty')"
      />
      <ul v-else class="m-0 grid list-none gap-3 p-0" :aria-label="t('accounts.devices.title')">
        <li v-for="device in devices.devices" :key="device.id" class="flex min-w-0 items-start gap-3 rounded-z-lg bg-z-fill-alter p-4">
          <MonitorSmartphone class="mt-0.5 size-5 shrink-0 text-z-text-secondary" aria-hidden="true" />
          <div class="min-w-0 flex-1">
            <div class="flex flex-wrap items-center gap-2">
              <span class="wrap-anywhere font-emphasis text-z-text">{{ device.name || t('accounts.devices.unknown') }}</span>
              <ZTag v-if="device.current" type="primary" size="small">
                {{ t('accounts.devices.current') }}
              </ZTag>
              <ZTag v-else-if="device.credentialSession" type="primary" size="small">
                {{ t('accounts.devices.credentialSession') }}
              </ZTag>
              <ZTag v-if="device.trusted" type="success" size="small">
                {{ t('accounts.devices.trusted') }}
              </ZTag>
            </div>
            <p v-if="device.platform || device.apps.length" class="mb-0 mt-1 wrap-anywhere text-z-sm text-z-text-secondary">
              {{ [device.platform, ...device.apps].filter(Boolean).join(' · ') }}
            </p>
            <p v-if="device.location" class="mb-0 mt-1 wrap-anywhere text-z-sm text-z-text-secondary">
              {{ device.location }}
            </p>
            <p v-if="device.signedInAtDisplay" class="mb-0 mt-1 text-z-xs text-z-text-tertiary">
              {{ t('accounts.devices.signedIn', { time: device.signedInAtDisplay }) }}
            </p>
          </div>
          <ZIconButton
            text type="danger" class="shrink-0" :disabled="disabled || !device.canSignOut"
            :aria-label="t('accounts.devices.signOut')"
            :aria-description="device.canSignOut ? undefined : t('accounts.devices.currentProtected')"
            @click="signOut({ scope: 'one', deviceId: device.id })"
          >
            <LogOut class="size-4" />
          </ZIconButton>
        </li>
      </ul>
    </div>
    <template #footer>
      <div class="flex w-full flex-wrap items-center justify-end gap-2">
        <span v-if="devices" class="mr-auto text-z-xs text-z-text-tertiary">
          {{ t('accounts.devices.checked', { time: devices.checkedAtDisplay }) }}
        </span>
        <ZButton :disabled="disabled" :aria-busy="loading" @click="load">
          <template #icon>
            <RefreshCw class="size-4" :class="loading ? 'animate-spin motion-reduce:animate-none' : undefined" />
          </template>
          {{ t('common.actions.refresh') }}
        </ZButton>
        <ZButton v-if="devices" type="danger" :disabled="disabled" @click="confirmAll = true">
          {{ t('accounts.devices.signOutAll') }}
        </ZButton>
      </div>
    </template>
  </ZDialog>
  <ZConfirmDialog
    v-model="confirmAll" :title="t('accounts.devices.confirmAllTitle')" :description="t('accounts.devices.confirmAll')"
    :confirm-text="t('accounts.devices.signOutAll')" destructive @confirm="signOut({ scope: 'all', confirmed: true })"
  >
    <AccountIdentityCell :account="account" show-plan class="rounded-z bg-z-fill-quaternary p-2 sm:p-3" />
  </ZConfirmDialog>
</template>
