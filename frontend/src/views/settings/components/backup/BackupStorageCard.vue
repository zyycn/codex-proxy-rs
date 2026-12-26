<script setup lang="ts">
import type { StorageForm } from './useBackupSettings'
import { ZButton, ZCard, ZCheckbox, ZForm, ZFormItem, ZInput, ZSegmented } from '@codex-proxy/ui'

import { CircleAlert, CircleCheck, DatabaseZap, Save } from '@lucide/vue'

import { computed } from 'vue'
import { I18nT, useI18n } from 'vue-i18n'

defineProps<{
  disabled: boolean
  saving: boolean
  testing: boolean
  storageDirty: boolean
  secretConfigured: boolean
  verified: boolean
}>()

const emit = defineEmits<{
  save: []
  test: []
  openR2Guide: []
}>()

const { t } = useI18n({ useScope: 'global' })

const backendOptions = [
  { label: 'S3 / R2', value: 's3' },
  { label: 'GCS', value: 'gcs' },
]
const storage = defineModel<StorageForm>('storage', { required: true })
const isGcs = computed(() => storage.value.storageBackend === 'gcs')

function updateStorage<Key extends keyof StorageForm>(key: Key, value: StorageForm[Key]) {
  storage.value = { ...storage.value, [key]: value }
}

function selectBackend(value: string) {
  if (value === 's3' || value === 'gcs')
    updateStorage('storageBackend', value)
}
</script>

<template>
  <ZCard :header="t('settings.backup.storage.title')">
    <template #description>
      <template v-if="isGcs">
        {{ t('settings.backup.storage.gcsDescription') }}
        <span v-if="secretConfigured" class="block text-z-warning-text">{{ t('settings.backup.storage.clearS3Credentials') }}</span>
      </template>
      <I18nT v-else keypath="settings.backup.storage.description" tag="span" scope="global" class="text-z-text-secondary">
        <template #service>
          <ZButton
            link
            class="p-0! text-z-link! hover:text-z-link-hover! [font:inherit]!"
            @click="emit('openR2Guide')"
          >
            Cloudflare R2
          </ZButton>
        </template>
      </I18nT>
    </template>

    <template #actions>
      <div class="flex flex-wrap items-center justify-end gap-2">
        <ZSegmented
          class="max-sm:w-full"
          :model-value="storage.storageBackend"
          :options="backendOptions"
          :aria-label="t('settings.backup.storage.backend')"
          :disabled="disabled"
          @update:model-value="selectBackend"
        />
        <ZButton
          :loading="testing"
          :disabled="disabled || storageDirty"
          @click="emit('test')"
        >
          <template #icon>
            <CircleCheck v-if="verified" class="size-4 text-z-success-text" />
            <CircleAlert v-else class="size-4 text-z-warning-text" />
          </template>
          {{ testing ? t('settings.backup.storage.testing') : t('settings.backup.storage.test') }}
        </ZButton>
        <ZButton type="primary" :loading="saving" :disabled="disabled" @click="emit('save')">
          <template #icon>
            <Save class="size-4" />
          </template>
          {{ saving ? t('settings.backup.schedule.saving') : t('common.actions.save') }}
        </ZButton>
      </div>
    </template>

    <div class="@container">
      <ZForm class="@md:grid-cols-2 @md:items-end" :class="{ '@5xl:grid-cols-3': !isGcs }">
        <ZFormItem v-if="!isGcs" :label="t('settings.backup.storage.endpointAddress')" :description="t('settings.backup.storage.endpointHelp')">
          <ZInput
            :model-value="storage.endpoint" :disabled="disabled"
            :aria-label="t('settings.backup.storage.endpointAddress')"
            placeholder="https://<account_id>.r2.cloudflarestorage.com"
            @update:model-value="updateStorage('endpoint', $event)"
          >
            <template #prefix>
              <DatabaseZap class="size-4" />
            </template>
          </ZInput>
        </ZFormItem>

        <ZFormItem v-if="!isGcs" :label="t('settings.backup.storage.region')" :description="t('settings.backup.storage.regionHelp')">
          <ZInput :model-value="storage.region" :disabled="disabled" :aria-label="t('settings.backup.storage.region')" @update:model-value="updateStorage('region', $event)" />
        </ZFormItem>

        <ZFormItem :label="t('settings.backup.storage.bucket')" :description="t('settings.backup.storage.privateBucketName')">
          <ZInput :model-value="storage.bucket" :disabled="disabled" :aria-label="t('settings.backup.storage.bucket')" @update:model-value="updateStorage('bucket', $event)" />
        </ZFormItem>

        <ZFormItem :label="t('settings.backup.storage.objectKeyPrefix')" :description="isGcs ? t('settings.backup.storage.gcsPrefixHelp') : t('settings.backup.storage.prefixHelp')">
          <ZInput :model-value="storage.prefix" :disabled="disabled" :aria-label="t('settings.backup.storage.objectKeyPrefix')" @update:model-value="updateStorage('prefix', $event)" />
        </ZFormItem>

        <ZFormItem v-if="!isGcs" :label="t('settings.backup.storage.accessKeyId')" :description="t('settings.backup.storage.credentialsLabel')">
          <ZInput
            :model-value="storage.accessKeyId" :disabled="disabled"
            :aria-label="t('settings.backup.storage.accessKeyId')"
            show-password
            autocomplete="off"
            @update:model-value="updateStorage('accessKeyId', $event)"
          />
        </ZFormItem>

        <ZFormItem v-if="!isGcs" :label="t('settings.backup.storage.secretAccessKey')" :description="t('settings.backup.storage.objectStorageSpecificSecret')">
          <ZInput
            :model-value="storage.secretAccessKey" :disabled="disabled"
            :placeholder="secretConfigured ? t('settings.backup.storage.keepSecret') : undefined"
            :aria-label="t('settings.backup.storage.secretAccessKey')"
            show-password
            autocomplete="new-password"
            @update:model-value="updateStorage('secretAccessKey', $event)"
          />
        </ZFormItem>

        <div v-if="!isGcs" class="col-span-full flex items-center gap-4">
          <ZCheckbox :model-value="storage.forcePathStyle" :disabled="disabled" :label="t('settings.backup.storage.forcePathStyle')" @update:model-value="updateStorage('forcePathStyle', $event)" />
        </div>
      </ZForm>
    </div>
  </ZCard>
</template>
