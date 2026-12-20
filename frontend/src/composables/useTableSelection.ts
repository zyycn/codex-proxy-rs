import type { TableRowKey } from '@codex-proxy/ui'
import { computed, ref } from 'vue'

// 宿主按字符串 ID 维护跨页业务记录，表格只收发有序行键。
export function useTableSelection(selectedIds = ref(new Set<string>())) {
  const selectedRowKeys = computed({
    get: () => [...selectedIds.value],
    set: (keys: TableRowKey[]) => { selectedIds.value = new Set(keys.map(String)) },
  })
  return { selectedIds, selectedRowKeys }
}
