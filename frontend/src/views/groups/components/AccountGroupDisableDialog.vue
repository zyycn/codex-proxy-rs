<script setup lang="ts">
import type { AccountGroup } from '@/api'
import { ZConfirmDialog } from '@codex-proxy/ui'
import { shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { getApiKeys } from '@/api'
import { useRequestState } from '@/composables/useRequestState'

const props = defineProps<{
  group: AccountGroup | null
  loading: boolean
}>()
const emit = defineEmits<{ confirm: [] }>()
const open = defineModel<boolean>({ required: true })
const { t } = useI18n({ useScope: 'global' })
const referencedKeyNames = shallowRef<string[]>([])
const request = useRequestState()

watch(() => open.value ? props.group : null, async (group) => {
  if (group)
    referencedKeyNames.value = []
  if (!group?.clientKeyCount) {
    request.invalidate()
    return
  }

  // 列表已给出影响数量，只有确认禁用时才需要逐页查询关联名称
  const id = request.start()
  try {
    const names: string[] = []
    let cursor: string | undefined
    do {
      const result = await getApiKeys({ limit: 200, cursor }, { signal: request.signal })
      if (!request.isCurrent(id))
        return
      for (const key of result.items) {
        if (key.groups.some(item => item.id === group.id))
          names.push(key.name || key.prefix)
      }
      cursor = result.nextCursor ?? undefined
    } while (cursor)
    referencedKeyNames.value = names
  }
  catch (error) {
    request.fail(id, error)
  }
  finally {
    request.finish(id)
  }
}, { immediate: true })
</script>

<template>
  <ZConfirmDialog
    v-model="open"
    :title="t('groups.page.disableAccountGrouping')"
    :description="t('groups.page.disableDescription')"
    :confirm-text="t('groups.page.confirmDisable')"
    :loading="loading"
    @confirm="emit('confirm')"
  >
    <p class="m-0">
      {{ t('groups.page.disable', { name: group?.name }) }}
    </p>
    <p v-if="referencedKeyNames.length > 0" class="mt-2 mb-0 text-z-warning-text">
      {{ t('groups.page.affectedApiKeys', { count: referencedKeyNames.length, value: referencedKeyNames.join('、') }) }}
    </p>
    <p v-else-if="group?.clientKeyCount" class="mt-2 mb-0 text-z-warning-text">
      {{ t('groups.page.affectedKeys', { count: group.clientKeyCount }) }}
    </p>
  </ZConfirmDialog>
</template>
