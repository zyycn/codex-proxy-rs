import type { ReplayDiagnosis, UsageListRecord, UsageRecordDetail } from '@/api'
import { computed, shallowReactive, shallowRef } from 'vue'
import { getUsageRecordDetail } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { isErrorUsageRecord } from '../utils/detail'

export function useUsageRecordDetail() {
  const visible = shallowRef(false)
  const activeId = shallowRef('')
  const initialError = shallowRef(false)
  const replay = shallowRef<ReplayDiagnosis | null>(null)
  // 仅保留本次弹窗的两条详情，切回时无需再次请求
  const details = shallowReactive(new Map<string, UsageRecordDetail>())
  const record = computed(() => details.get(activeId.value))
  const request = useRequestState()
  const isError = computed(() => {
    if (record.value)
      return isErrorUsageRecord(record.value)
    return replay.value
      ? activeId.value === replay.value.failure.id
      : initialError.value
  })

  async function load(id: string) {
    activeId.value = id
    const sequence = request.start()
    try {
      if (details.has(id))
        return
      const detail = await getUsageRecordDetail({ id }, { signal: request.signal, silent: true })
      if (!request.isCurrent(sequence))
        return
      details.set(id, detail)
      replay.value ??= detail.replay
    }
    catch (cause) {
      request.fail(sequence, cause)
    }
    finally {
      request.finish(sequence)
    }
  }

  function open(row: UsageListRecord) {
    initialError.value = isErrorUsageRecord(row)
    details.clear()
    replay.value = null
    visible.value = true
    void load(row.id)
  }

  return {
    visible,
    activeId,
    record,
    replay,
    isError,
    loading: request.loading,
    error: request.error,
    open,
    load,
    cancel: () => request.invalidate({ resetLoading: false }),
  }
}
