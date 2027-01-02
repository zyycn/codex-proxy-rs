import { createNotification } from '@codex-proxy/ui'
import { h } from 'vue'
import NotificationDetails from '@/components/NotificationDetails.vue'
import { uiLocale } from '@/i18n'

export const notification = createNotification({ locale: uiLocale })

// 单条详情在宽度足够时直接显示，批量结果始终先显示汇总
export function notificationMessage(summary: string, details: string | string[]) {
  const inline = typeof details === 'string' && !details.includes('\n')
  const rows = (Array.isArray(details)
    ? details
    : [details]).filter(text => text && text !== summary)
  return rows.length
    ? h(NotificationDetails, { summary, details: rows, inline })
    : summary
}
