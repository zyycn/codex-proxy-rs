import type { TableColumn, TableSort, TableSortState } from '@codex-proxy/ui'
import type { MaybeRefOrGetter } from 'vue'
import { useStorage } from '@vueuse/core'
import { computed, toValue, watch } from 'vue'

function firstSort(state: TableSortState): TableSort | undefined {
  const first = Object.entries(state)[0]
  if (first)
    return { key: first[0], direction: first[1] }
}

export function useTableSortState<Row extends object>(
  source: MaybeRefOrGetter<TableColumn<Row>[]>,
  tableId: string,
) {
  const keys = computed(() => new Set(toValue(source)
    .filter(column => column.sortable)
    .map(column => typeof column.sortable === 'string'
      ? column.sortable
      : column.key)))

  function readState(value: string): TableSortState {
    try {
      const parsed: unknown = JSON.parse(value)
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed))
        return {}

      // 兼容旧版单列排序偏好
      const entries: [string, unknown][] = 'key' in parsed && typeof parsed.key === 'string' && 'direction' in parsed
        ? [
            [parsed.key, parsed.direction],
          ]
        : Object.entries(parsed)
      const state: TableSortState = {}
      for (const [key, direction] of entries) {
        if (keys.value.has(key) && (direction === 'asc' || direction === 'desc'))
          state[key] = direction
      }
      return state
    }
    catch {
      // 损坏的本地偏好回退到默认排序，不影响列表查询
      return {}
    }
  }

  const state = useStorage<TableSortState>(`codex-proxy:table-sort:${tableId}`, {}, undefined, {
    shallow: true,
    writeDefaults: false,
    // 其他标签页的偏好在下次进入时读取，避免当前排序与分页游标失配
    listenToStorageChanges: false,
    serializer: {
      read: readState,
      write: value => JSON.stringify(Object.keys(value).length === 1
        ? firstSort(value)
        : value),
    },
  })

  // 隐藏列时一并移除其排序，避免剩余表头显示的优先级与列表不符
  watch(keys, (visible) => {
    const entries = Object.entries(state.value)
    if (entries.some(([key]) => !visible.has(key)))
      state.value = Object.fromEntries(entries.filter(([key]) => visible.has(key)))
  })
  return state
}

export function useTableSort<Row extends object>(
  source: MaybeRefOrGetter<TableColumn<Row>[]>,
  tableId: string,
) {
  const state = useTableSortState(source, tableId)
  return computed<TableSort | undefined>({
    get: () => firstSort(state.value),
    set: (rule) => {
      state.value = rule
        ? { [rule.key]: rule.direction }
        : {}
    },
  })
}
