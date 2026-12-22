<script setup lang="ts">
import type { ProtectionDraft, SessionProtectionDraft } from './policy'
import { ZButton, ZCard, ZCheckbox, ZFormItem, ZInput, ZSegmented, ZSwitch } from '@codex-proxy/ui'
import { Gauge, MessageSquareText, Plus } from '@lucide/vue'
import { computed, shallowRef, useId, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import HelpPopover from '@/components/HelpPopover.vue'
import { protectionLimits, trimProtectionText } from './policy'
import ProtectionFields from './ProtectionFields.vue'

defineProps<{ disabled: boolean }>()

const { t } = useI18n({ useScope: 'global' })
const account = defineModel<ProtectionDraft>('account', { required: true })
const session = defineModel<SessionProtectionDraft>('session', { required: true })
const scope = shallowRef<'account' | 'session'>('account')
const options = computed(() => [
  {
    label: t('settings.errorProtection.account'),
    value: 'account',
  },
  {
    label: t('settings.errorProtection.session'),
    value: 'session',
  },
])
const active = computed(() => scope.value === 'account'
  ? account.value
  : session.value)
const accountFields = useTemplateRef('accountFields')
const sessionFields = useTemplateRef('sessionFields')
const probeModelId = useId()
const remainingSeconds = '{remaining_seconds}'
const exampleSeconds = 120
const messagePreview = computed(() => trimProtectionText(session.value.message).replaceAll(remainingSeconds, String(exampleSeconds)))

function addRule() {
  const fields = scope.value === 'account'
    ? accountFields
    : sessionFields
  fields.value?.addRule()
}

function showField(path: string) {
  if (path.startsWith('sessionErrorProtection.'))
    scope.value = 'session'
  else if (path.startsWith('accountErrorProtection.'))
    scope.value = 'account'
}

defineExpose({ showField })
</script>

<template>
  <ZCard
    class="@container"
    :header="t('settings.errorProtection.title')"
    :description="scope === 'account' ? t('settings.errorProtection.description') : t('settings.errorProtection.sessionDescription')"
  >
    <template #actions>
      <ZSwitch
        v-model="active.enabled"
        :disabled="disabled"
        :aria-label="scope === 'account' ? t('settings.errorProtection.enable') : t('settings.errorProtection.enableSession')"
        :active-text="t('common.values.on')"
        :inactive-text="t('common.values.off')"
        inline-prompt
        :width="56"
      />
    </template>
    <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
      <div class="flex min-w-0 items-center gap-1">
        <span class="text-z-sm font-emphasis text-z-text-secondary @max-xl:hidden">{{ t('settings.errorProtection.anyRule') }}</span>
        <HelpPopover :label="t('settings.errorProtection.matchingHelpTitle')" wide>
          <div class="grid gap-2">
            <p class="font-emphasis text-z-text">
              {{ t('settings.errorProtection.anyRule') }}
            </p>
            <p>{{ t('settings.errorProtection.matchingHelp') }}</p>
            <p>{{ t('settings.errorProtection.missingHelp') }}</p>
            <p>{{ t('settings.errorProtection.limitsHelp') }}</p>
          </div>
        </HelpPopover>
      </div>
      <div class="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-3">
        <ZSegmented v-model="scope" size="small" :options="options" :aria-label="t('settings.errorProtection.title')" />
        <ZButton size="small" :disabled="disabled || active.rules.length >= protectionLimits.rules" @click="addRule">
          <template #icon>
            <Plus class="size-3.5" />
          </template>
          {{ t('settings.errorProtection.addRule') }}
        </ZButton>
      </div>
    </div>
    <ProtectionFields v-show="scope === 'account'" ref="accountFields" v-model="account" scope="accountErrorProtection" :disabled="disabled">
      <ZFormItem
        prop="accountErrorProtection.probeModel"
        :label="t('settings.errorProtection.recoveryProbeModel')"
        :description="t('settings.errorProtection.probeModelHelp')"
        :for="probeModelId"
      >
        <template #extra>
          <ZCheckbox
            v-model="account.probeEnabled"
            :disabled="disabled || !account.enabled"
            :label="t('settings.errorProtection.requireSuccessfulProbe')"
          />
        </template>
        <ZInput
          :id="probeModelId"
          v-model="account.probeModel"
          :disabled="disabled || !account.enabled || !account.probeEnabled"
          :aria-label="t('settings.errorProtection.recoveryProbeModel')"
          :placeholder="t('settings.errorProtection.modelPlaceholder')"
        >
          <template #prefix>
            <Gauge class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>
    </ProtectionFields>
    <ProtectionFields v-show="scope === 'session'" ref="sessionFields" v-model="session" scope="sessionErrorProtection" :disabled="disabled">
      <ZFormItem
        prop="sessionErrorProtection.message"
        :label="t('settings.errorProtection.message')"
        :description="t('settings.errorProtection.freezeMessageHelp')"
      >
        <template #label-extra>
          <HelpPopover :label="t('settings.errorProtection.freezeMessageTitle')" wide>
            <div class="grid gap-3 whitespace-pre-line">
              <p>{{ t('settings.errorProtection.freezeMessageTiming') }}</p>
              <div class="grid gap-1">
                <code class="w-fit select-all font-mono text-z-text">{{ remainingSeconds }}</code>
                <p>{{ t('settings.errorProtection.freezeMessageParameter') }}</p>
              </div>
              <div v-if="messagePreview" class="grid gap-1">
                <span class="font-emphasis">{{ t('settings.errorProtection.freezeMessageExample', { seconds: exampleSeconds }) }}</span>
                <p class="rounded-z bg-z-fill-quaternary p-2 text-z-text wrap-anywhere">
                  {{ messagePreview }}
                </p>
              </div>
            </div>
          </HelpPopover>
        </template>
        <ZInput
          v-model="session.message"
          :disabled="disabled || !session.enabled"
          :aria-label="t('settings.errorProtection.message')"
        >
          <template #prefix>
            <MessageSquareText class="size-4" />
          </template>
        </ZInput>
      </ZFormItem>
    </ProtectionFields>
  </ZCard>
</template>
