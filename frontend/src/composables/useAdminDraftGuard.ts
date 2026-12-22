import type { Ref } from 'vue'
import type { RouteLocationNormalized } from 'vue-router'
import { useEventListener } from '@vueuse/core'
import { onBeforeRouteLeave } from 'vue-router'
import { useAuthStore } from '@/stores/modules/auth'

export function useAdminDraftGuard(
  dirty: Readonly<Ref<boolean>>,
  canLeave: (to: RouteLocationNormalized) => boolean | Promise<boolean>,
) {
  const auth = useAuthStore()
  // 退出或续期失败后已无法保存草稿，确认框和进行中的保存都不能阻止返回登录页
  onBeforeRouteLeave(to => !auth.isAdmin || canLeave(to))
  useEventListener(() => auth.isAdmin && dirty.value
    ? window
    : undefined, 'beforeunload', (event: BeforeUnloadEvent) => {
    event.preventDefault()
    event.returnValue = ''
  })
}
