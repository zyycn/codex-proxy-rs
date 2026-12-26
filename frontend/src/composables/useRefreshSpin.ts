import type { TemplateRef, WatchSource } from 'vue'
import { computed, shallowRef, toValue, watch } from 'vue'

export function useRefreshSpin(refreshing: WatchSource<boolean>, refreshIcon: TemplateRef<HTMLElement>) {
  const finishing = shallowRef(false)
  const spinning = computed(() => toValue(refreshing) || finishing.value)

  // 请求结束后只让图标转完当前圈，不延迟数据更新。
  watch(refreshing, async (active) => {
    if (active)
      return
    const spin = refreshIcon.value?.getAnimations()[0]
    if (!spin?.effect)
      return
    const { currentIteration, progress } = spin.effect.getComputedTiming()
    if (currentIteration && progress === 0)
      return
    finishing.value = true
    spin.effect.updateTiming({ iterations: (currentIteration ?? 0) + 1 })
    await spin.finished.catch(() => undefined)
    finishing.value = false
  })

  return spinning
}
