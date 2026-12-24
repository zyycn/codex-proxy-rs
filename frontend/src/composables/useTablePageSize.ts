import { useStorage } from '@vueuse/core'

// 只恢复主列表的 ZPagination 默认选项，避免无效偏好进入首次查询。
const pageSizes = [10, 20, 50, 100]

export function useTablePageSize(tableId: string, initialPageSize: number) {
  return useStorage(`codex-proxy:table-page-size:${tableId}`, initialPageSize, undefined, {
    shallow: true,
    writeDefaults: false,
    // 其他标签页修改条数时，当前列表的结果与游标仍对应原来的条数。
    listenToStorageChanges: false,
    serializer: {
      read: value => pageSizes.find(size => String(size) === value) ?? initialPageSize,
      write: String,
    },
  })
}
