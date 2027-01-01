import type { TableRowKey } from '@codex-proxy/ui'
import { shallowReactive } from 'vue'

export function useDetailRowExpansion() {
  const expanded = shallowReactive<TableRowKey[]>([])

  function toggleRow(key: TableRowKey) {
    const index = expanded.indexOf(key)
    if (index === -1)
      expanded.push(key)
    else
      expanded.splice(index, 1)
  }

  return { expanded, toggleRow }
}
