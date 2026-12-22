import type { TableColumn } from '@codex-proxy/ui'
import { t } from '@/i18n'

// 管理列表默认只给数据列开启调宽。接入 useTableColumns 的表格会保留列宽偏好。
export function defineResizableColumns<Row extends object>(columns: TableColumn<Row>[]): TableColumn<Row>[] {
  return columns.map((column) => {
    const kind = column.type === 'selection' || column.type === 'index'
      ? column.type
      : column.kind
    if (column.resizable != null || kind === 'selection' || kind === 'expander' || kind === 'index' || kind === 'actions')
      return column
    return { ...column, resizable: true }
  })
}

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
