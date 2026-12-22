<script setup lang="ts">
import { ZButton, ZDialog, ZScrollbar, ZSegmented } from '@codex-proxy/ui'
import { computed, nextTick, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { useUsageRecordDetail } from '../composables/useUsageRecordDetail'
import DiagnosticsDownloadButton from './DiagnosticsDownloadButton.vue'
import UsageDetailState from './UsageDetailState.vue'
import UsageErrorDetail from './UsageErrorDetail.vue'
import UsageRecordDetail from './UsageRecordDetail.vue'
import UsageReplayDiagnosis from './UsageReplayDiagnosis.vue'

const { t } = useI18n({ useScope: 'global' })
const { visible, activeId, record, replay, isError, loading, error, open, load, cancel } = useUsageRecordDetail()
const body = useTemplateRef('body')
const overview = useTemplateRef('overview')
const options = computed(() => {
  const pair = replay.value
  if (!pair?.recovery)
    return []
  return [
    {
      value: pair.failure.id,
      label: t('usage.replay.failure'),
    },
    {
      value: pair.recovery.id,
      label: pair.verified
        ? t('usage.replay.recovery')
        : t('usage.replay.candidate'),
    },
  ]
})

const title = computed(() => {
  if (options.value.length)
    return t('usage.replay.details')
  return isError.value
    ? t('usage.error.errorDetails')
    : t('usage.request.usageRecordDetails')
})

// 首次切换保持上方诊断区的可见范围，切回时恢复各自的阅读位置
const positions = new Map<string, number>()
async function switchRequest(id: string) {
  const viewport = body.value?.wrapRef
  const sharedOffset = Math.min(viewport?.scrollTop ?? 0, overview.value?.offsetHeight ?? 0)
  if (viewport)
    positions.set(activeId.value, viewport.scrollTop)
  void load(id)
  await nextTick()
  if (viewport && activeId.value === id)
    viewport.scrollTop = positions.get(id) ?? sharedOffset
}

defineExpose({ open })
</script>

<template>
  <ZDialog
    v-model="visible"
    :title="title"
    :description="t('usage.request.description')"
    :type="isError && !options.length ? 'danger' : 'info'"
    destroy-on-close
    width="64rem"
    :body-scrollable="false"
    @close="cancel"
    @closed="positions.clear()"
  >
    <ZScrollbar ref="body" class="-mr-2 pr-2 sm:-mr-3 sm:pr-3" :height="options.length ? 'min(42rem, 100dvh)' : undefined">
      <div class="grid min-w-0">
        <div v-if="replay?.verified" ref="overview" class="min-w-0 pb-4">
          <UsageReplayDiagnosis :replay="replay" />
        </div>
        <div v-if="options.length" class="sticky top-0 z-10 flex min-w-0 justify-end bg-z-modal-bg pb-4">
          <ZSegmented class="w-full sm:w-auto" :model-value="activeId" :aria-label="t('usage.replay.switchRequest')" :options="options" @update:model-value="switchRequest" />
        </div>
        <UsageDetailState v-if="loading || error" :variant="isError ? 'error' : 'request'" :loading="loading" :error="error" @retry="load(activeId)" />
        <UsageErrorDetail v-else-if="record && isError" :record="record" />
        <UsageRecordDetail v-else-if="record" :record="record" />
      </div>
    </ZScrollbar>

    <template #footer>
      <DiagnosticsDownloadButton :request-id="record?.requestId" :active="visible && !loading" />
      <ZButton type="primary" @click="visible = false">
        {{ t('common.actions.close') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
