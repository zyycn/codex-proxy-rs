<script setup lang="ts">
import type { Account } from '@/api'
import { ZButton, ZDialog, ZIconButton, ZSelect } from '@codex-proxy/ui'
import { RefreshCw } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import AccountIdentityCell from '@/components/account-identity-cell/index.vue'
import AccountStatusBadge from '../account-status-badge/index.vue'
import { useAccountConnectionTest } from './useAccountConnectionTest'

const props = defineProps<{ accounts: Account[] }>()
const emit = defineEmits<{ completed: [] }>()
const { t } = useI18n({ useScope: 'global' })
const {
  showConnectionTestModal: open,
  testingAccount,
  connectionTestStatus: status,
  connectionTestModel: model,
  connectionTestLogs: logs,
  connectionTestError: error,
  connectionTestStartedAt: startedAt,
  connectionTestFinishedAt: finishedAt,
  connectionTestDurationMs: durationMs,
  testingAccountId,
  loadingConnectionTestModels: loadingModels,
  refreshingConnectionTestModels: refreshingModels,
  connectionTestSelectedModel: selectedModel,
  connectionTestModelOptions: modelOptions,
  connectionTestStatusView: statusView,
  openConnectionTest,
  handleRefreshConnectionTestModels,
  handleTestConnection,
} = useAccountConnectionTest(() => emit('completed'))

// 测试结束后跟随列表回读，避免弹窗继续显示测试前的限制
const currentAccount = computed(() => props.accounts.find(item => item.id === testingAccount.value?.id))
const account = computed(() => currentAccount.value ?? testingAccount.value)

defineExpose({ open: openConnectionTest, testingAccountId })

function connectionLogClass(tone: string) {
  if (tone === 'success')
    return 'text-z-success-text'
  if (tone === 'danger')
    return 'text-z-error-text'
  if (tone === 'info')
    return 'text-z-info-text'
  return 'text-z-text-secondary'
}
</script>

<template>
  <ZDialog
    v-model="open"
    :title="t('accounts.connectionTest.title')"
    :description="t('accounts.connectionTest.description')"
    type="info"
    width="48rem"
    @close="open = false"
  >
    <div v-if="account" class="flex flex-col gap-4">
      <section
        class="flex items-center justify-between gap-4 rounded-z-card bg-z-fill-quaternary px-4 py-3"
      >
        <AccountIdentityCell :account="account" size="lg" show-plan show-notes />
        <AccountStatusBadge
          v-if="currentAccount"
          :quota="account.quota"
          :status="account.status"
          :proxy-paused="account.enabled && account.outboundProxySummary?.requestsBlocked"
          :error-reason="account.errorReason"
          :error-message="account.errorMessage"
          :rate-limit-recovery-display="account.quota.rateLimitRecoveryDisplay"
          :rate-limit-reason="account.quota.rateLimitReason"
          :protection-rules="account.quota.protectionRules"
          :recovery-probe-required="account.quota.recoveryProbeRequired"
          :next-refresh-at="account.nextRefreshAt"
          :next-refresh-at-display="account.nextRefreshAtDisplay"
          variant="pill"
        />
      </section>

      <section class="rounded-z-card bg-z-fill-quaternary px-4 py-3">
        <div class="grid gap-2">
          <div class="flex min-h-8 items-center justify-between gap-3">
            <span class="text-z-sm font-heavy text-z-text-quaternary">
              {{ t('accounts.connectionTest.model') }}
            </span>
            <ZIconButton
              text
              size="small"
              :aria-label="t('accounts.connectionTest.refreshModels')"
              :loading="refreshingModels"
              :disabled="status === 'running' || loadingModels || account.outboundProxySummary?.requestsBlocked"
              @click="handleRefreshConnectionTestModels()"
            >
              <template #loading>
                <RefreshCw class="size-3.5 animate-spin motion-reduce:animate-none" />
              </template>
              <RefreshCw class="size-3.5" />
            </ZIconButton>
          </div>
          <ZSelect
            v-model="selectedModel"
            filterable
            :aria-label="t('accounts.connectionTest.model')"
            :options="modelOptions"
            :disabled="status === 'running' || loadingModels || refreshingModels"
            :placeholder="loadingModels ? t('accounts.connectionTest.loadingModels') : t('accounts.connectionTest.modelPlaceholder')"
            :no-data-text="t('accounts.connectionTest.noModels')"
          />
        </div>
      </section>

      <section class="rounded-z-card bg-z-fill-quaternary p-4">
        <div class="flex min-w-0 items-start gap-3">
          <span
            class="inline-flex size-10 shrink-0 items-center justify-center rounded-lg"
            :class="statusView.badge"
          >
            <component
              :is="statusView.icon"
              class="size-5"
              :class="[statusView.iconClass, status === 'running' && 'motion-safe:animate-pulse']"
            />
          </span>
          <div class="min-w-0">
            <p class="m-0 text-[16px] font-heavy text-z-text">
              {{ statusView.label }}
            </p>
            <p
              class="mt-1.5 mb-0 text-z leading-normal font-emphasis text-z-text-secondary"
            >
              {{ statusView.description }}
            </p>
          </div>
        </div>

        <div class="mt-4 grid gap-3 sm:grid-cols-3">
          <div class="rounded-lg bg-z-bg-container px-3 py-2.5">
            <p class="m-0 text-z-xs font-heavy text-z-text-quaternary">
              {{ t('accounts.concurrency.startTime') }}
            </p>
            <p class="mt-1.5 mb-0 font-mono text-z-sm font-emphasis text-z-text">
              {{ startedAt || '-' }}
            </p>
          </div>
          <div class="rounded-lg bg-z-bg-container px-3 py-2.5">
            <p class="m-0 text-z-xs font-heavy text-z-text-quaternary">
              {{ t('accounts.connectionTest.completedAt') }}
            </p>
            <p class="mt-1.5 mb-0 font-mono text-z-sm font-emphasis text-z-text">
              {{ finishedAt || '-' }}
            </p>
          </div>
          <div class="rounded-lg bg-z-bg-container px-3 py-2.5">
            <p class="m-0 text-z-xs font-heavy text-z-text-quaternary">
              {{ t('accounts.connectionTest.duration') }}
            </p>
            <p class="mt-1.5 mb-0 font-mono text-z-sm font-emphasis whitespace-nowrap text-z-text">
              {{ durationMs !== null ? `${durationMs} ms` : '-' }}
            </p>
          </div>
        </div>

        <div class="mt-3 rounded-lg bg-z-bg-container px-3 py-2.5">
          <p class="m-0 text-z-xs font-heavy text-z-text-quaternary">
            {{ t('accounts.connectionTest.model') }}
          </p>
          <p
            class="mt-1.5 mb-0 truncate font-mono text-z-sm font-emphasis text-z-text"
          >
            {{ model || '-' }}
          </p>
        </div>

        <div class="mt-3 rounded-lg bg-z-bg-container px-3 py-2.5">
          <p class="m-0 text-z-xs font-heavy text-z-text-quaternary">
            {{ t('accounts.connectionTest.events.title') }}
          </p>
          <div class="pt-2">
            <div v-if="logs.length === 0" class="text-z-sm font-emphasis text-z-text-quaternary">
              -
            </div>
            <div v-else class="flex flex-col gap-1.5">
              <div
                v-for="item in logs"
                :key="item.key"
                class="grid grid-cols-[54px_minmax(0,1fr)] gap-2 text-z-sm leading-[1.45] font-emphasis"
              >
                <span class="font-mono text-z-text-quaternary">{{ item.time }}</span>
                <div class="min-w-0">
                  <p
                    class="m-0 wrap-break-word"
                    :class="connectionLogClass(item.tone)"
                  >
                    {{ item.text }}
                  </p>
                  <div v-if="item.detail" class="mt-2 rounded-lg bg-z-fill-quaternary px-3 py-2">
                    <p
                      v-if="item.tone === 'danger'"
                      class="mt-0 mb-2 text-z-xs font-heavy text-z-text-quaternary"
                    >
                      {{ t('accounts.connectionTest.diagnostics') }}
                    </p>
                    <pre
                      class="m-0 whitespace-pre-wrap wrap-break-word font-mono text-z-xs leading-[1.6] font-emphasis text-z-text"
                      v-text="item.detail"
                    />
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      </section>
    </div>

    <template #footer>
      <ZButton @click="open = false">
        {{ t('common.actions.close') }}
      </ZButton>
      <ZButton
        type="primary"
        :loading="status === 'running'"
        :disabled="!account || account.outboundProxySummary?.requestsBlocked || loadingModels || refreshingModels || !selectedModel"
        @click="handleTestConnection()"
      >
        {{ logs.length > 0 || error ? t('accounts.connectionTest.retry') : t('accounts.connectionTest.start') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
