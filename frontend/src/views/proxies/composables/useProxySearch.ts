import type { Ref } from 'vue'
import { useTimeoutFn } from '@vueuse/core'
import { watch } from 'vue'

export function useProxySearch(search: Ref<string>, reload: () => void) {
  const { start, stop } = useTimeoutFn(reload, 300, { immediate: false })
  watch(() => search.value.trim(), () => start(), { flush: 'sync' })

  // 重开弹窗和保存后会立即加载首页，同步监听才能在清空时一并取消延迟查询
  function resetSearch() {
    search.value = ''
    stop()
  }

  return { resetSearch }
}
