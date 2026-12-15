import { t } from '@/i18n'

// 单按钮列给英文表头保留 72px。每增加一个小号图标按钮，列宽增加一个按钮和一道间距。
export function actionColumnWidth(count: 1 | 2 | 3) {
  return 72 + (count - 1) * 36
}

export function actionColumn(count: 1 | 2 | 3) {
  return {
    key: 'actions',
    label: t('common.fields.actions'),
    kind: 'actions',
    align: 'left',
    width: actionColumnWidth(count),
  } as const
}
