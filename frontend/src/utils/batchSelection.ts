import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'

export function checkBatchSelection(count: number, limit: number) {
  if (count > limit) {
    ZNotification.warning({
      message: t('common.batch.limitExceeded', { count, limit }),
    })
    return false
  }
  return count > 0
}
