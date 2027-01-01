import type { Ref } from 'vue'
import type { ApiKey } from '@/api'
import { deleteApiKeys, disableApiKey, enableApiKey, MAX_API_KEY_BATCH_SIZE } from '@/api'
import { useDeleteConfirmation } from '@/composables/useDeleteConfirmation'
import { useIdSet } from '@/composables/useIdSet'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'

export function useApiKeyMutations(options: {
  selectedIds: Ref<Set<string>>
  reload: () => Promise<unknown>
}) {
  const deletion = useDeleteConfirmation<ApiKey>({
    selectedIds: options.selectedIds,
    limit: MAX_API_KEY_BATCH_SIZE,
    submit: ids => deleteApiKeys(ids, { silent: true }),
    reload: options.reload,
    success: (count, single) => single
      ? t('common.feedback.deleted')
      : t('keys.actions.deletedApiKeyDeletedApiKeys', { count }),
  })
  const updatingStatusKeys = useIdSet<string>()
  const updatingStatusKeyIds = updatingStatusKeys.ids

  async function handleToggleStatus(key: ApiKey) {
    await updatingStatusKeys.run(key.id, async () => {
      try {
        const mutation = key.enabled ? disableApiKey : enableApiKey
        await mutation({ id: key.id })
        await options.reload()
        ZNotification.success({
          message: key.enabled
            ? t('common.status.disabled')
            : t('common.status.enabled'),
        })
      }
      catch {
        void options.reload()
      }
    })
  }

  return {
    ...deletion,
    updatingStatusKeyIds,
    handleToggleStatus,
  }
}
