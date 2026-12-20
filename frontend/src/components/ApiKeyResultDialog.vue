<script setup lang="ts">
import { ZButton, ZDialog, ZIconButton } from '@codex-proxy/ui'
import { Copy } from '@lucide/vue'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { useCopyText } from '@/composables/useCopyText'

const props = defineProps<{
  createdKey: string
  title: string
  description?: string
  notice: string
  masked?: boolean
}>()
const emit = defineEmits<{ close: [], closed: [] }>()
const open = defineModel<boolean>({ default: true })
const { t } = useI18n({ useScope: 'global' })
const copyText = useCopyText()
// 中间至少隐藏八位，其余首尾字符按可用宽度裁切
const fragmentLength = computed(() => Math.max(0, Math.floor((props.createdKey.length - 8) / 2)))
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="title"
    :description="description"
    type="success"
    width="36rem"
    @close="emit('close')"
    @closed="emit('closed')"
  >
    <div class="flex flex-col gap-4">
      <div class="rounded-z bg-z-warning-container px-4 py-3">
        <p class="m-0 text-z font-semibold text-z-warning-on-container">
          {{ notice }}
        </p>
      </div>
      <div>
        <p class="mb-2 text-z font-medium text-z-text-secondary">
          {{ t('common.fields.apiKey') }}
        </p>
        <div class="flex items-center gap-2">
          <code
            class="min-w-0 flex-1 rounded-z bg-z-fill-quaternary px-3 py-2.5 font-mono text-z text-z-text"
            :class="masked ? 'flex whitespace-nowrap' : 'break-all'"
          >
            <template v-if="masked">
              <span class="key-fragment">{{ createdKey.slice(0, fragmentLength) }}</span>
              <span class="shrink-0">****</span>
              <span class="key-fragment flex justify-end">
                <span class="shrink-0">{{ createdKey.slice(createdKey.length - fragmentLength) }}</span>
              </span>
            </template>
            <template v-else>
              {{ createdKey }}
            </template>
          </code>
          <ZIconButton text size="default" :aria-label="t('common.actions.copy')" @click="copyText(createdKey, { notifyWhenEmpty: true })">
            <Copy class="size-4" />
          </ZIconButton>
        </div>
      </div>
    </div>

    <template #footer="{ close }">
      <slot name="actions" />
      <ZButton type="primary" @click="close">
        {{ t('keys.created.iHaveSaved') }}
      </ZButton>
    </template>
  </ZDialog>
</template>

<style scoped>
.key-fragment {
  overflow: hidden;
  max-width: calc(50% - 2ch);
  max-width: round(down, calc(50% - 2ch), 1ch);
}
</style>
