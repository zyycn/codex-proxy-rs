import type { TableColumn } from '@codex-proxy/ui'
import type { MaybeRefOrGetter } from 'vue'
import { useTableColumns } from '@codex-proxy/ui'
import { toValue } from 'vue'

// 列设置默认允许用标尺调整数据列，保留各列显式指定的调宽选项。
export function useTableColumnSettings<Row extends object>(
  source: MaybeRefOrGetter<TableColumn<Row>[]>,
  tableId: string,
) {
  return useTableColumns(() => toValue(source).map((column) => {
    const kind = column.type === 'selection' || column.type === 'index'
      ? column.type
      : column.kind
    if (column.resizable != null || kind === 'selection' || kind === 'expander' || kind === 'index' || kind === 'actions')
      return column
    return { ...column, resizable: true }
  }), tableId)
}
