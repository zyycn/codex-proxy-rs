import type { Ref } from 'vue'
import type { BatchResult } from '@/api/types/batch'
import { computed, shallowRef } from 'vue'
import { notification as ZNotification } from '@/plugins/notification'
import { deletionRequestFailure, summarizeDeletion } from '@/utils/batchResult'
import { checkBatchSelection } from '@/utils/batchSelection'
import { useAsyncAction } from './useAsyncAction'

interface DeleteOptions<Row> {
  selectedIds: Ref<Set<string>>
  limit: number
  submit: (ids: string[], single: Row | null) => Promise<BatchResult<unknown>[]>
  reload: () => Promise<unknown>
  success: (count: number, single: boolean) => string
  partial?: (count: number, message: string) => string
}

export function useDeleteConfirmation<Row extends { id: string }>(options: DeleteOptions<Row>) {
  const showDeleteModal = shallowRef(false)
  const pendingDelete: Ref<Row | null> = shallowRef(null)
  const pendingIds = shallowRef<string[]>([])
  const deleteCount = computed(() => pendingIds.value.length)
  const action = useAsyncAction()

  function requestDelete(row?: Row) {
    if (action.loading.value || showDeleteModal.value)
      return
    if (!row && !checkBatchSelection(options.selectedIds.value.size, options.limit))
      return
    // 固定本次确认的范围，翻页、刷新或新增勾选不能扩大删除目标。
    pendingDelete.value = row ?? null
    pendingIds.value = row
      ? [row.id]
      : [...options.selectedIds.value]
    showDeleteModal.value = true
  }

  async function confirmDelete() {
    if (!showDeleteModal.value || !pendingIds.value.length)
      return
    await action.run(async () => {
      const ids = pendingIds.value
      const single = pendingDelete.value
      const results = await options.submit(ids, single).catch(deletionRequestFailure)
      const result = summarizeDeletion(ids, results)
      const remaining = new Set(options.selectedIds.value)
      for (const id of result.deselect)
        remaining.delete(id)
      options.selectedIds.value = remaining

      const retryIds = ids.filter(id => !result.deselect.has(id) && remaining.has(id))
      if (result.uncertain || !retryIds.length)
        showDeleteModal.value = false
      else
        pendingIds.value = retryIds

      await options.reload()
      if (result.failure) {
        const message = !result.uncertain && result.deletedCount && options.partial
          ? options.partial(result.deletedCount, result.failure)
          : result.failure
        ZNotification.error({ message })
      }
      else {
        ZNotification.success({
          message: options.success(result.deletedCount, !!single),
        })
      }
    })
  }

  return {
    showDeleteModal,
    pendingDelete,
    deleteCount,
    deleting: action.loading,
    requestDelete,
    confirmDelete,
  }
}
