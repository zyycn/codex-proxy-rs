import type { Ref } from 'vue'
import { useConfirmDialog } from '@vueuse/core'
import { onScopeDispose, shallowRef } from 'vue'
import { useAdminDraftGuard } from '@/composables/useAdminDraftGuard'

export function useSettingsLeaveGuard(hasChanges: Readonly<Ref<boolean>>) {
  const showLeaveConfirm = shallowRef(false)
  const { reveal, confirm, cancel } = useConfirmDialog(showLeaveConfirm)
  let discardChanges = false
  let pending: Promise<boolean> | undefined

  useAdminDraftGuard(hasChanges, (to) => {
    if (to.matched.some(record => record.path === '/settings') || !hasChanges.value)
      return true
    pending ??= reveal().then(result => !result.isCanceled).finally(() => {
      pending = undefined
    })
    return pending
  })

  function confirmLeave() {
    discardChanges = true
    showLeaveConfirm.value = false
  }

  // 等退场完成再决定导航，避免路由切换提前卸载确认框。
  function finishLeave() {
    if (discardChanges)
      confirm()
    else
      cancel()
    discardChanges = false
  }

  onScopeDispose(cancel)

  return { showLeaveConfirm, confirmLeave, finishLeave }
}
