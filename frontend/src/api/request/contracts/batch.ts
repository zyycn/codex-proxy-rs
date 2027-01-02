import type { ApiProblem } from './problem'
import { isApiProblem } from './problem'

export type BatchResult<T>
  = | { status: 'succeeded', data: T }
    | { status: 'failed', problem: ApiProblem }
    | { status: 'skipped' }

// 滚动升级时收到旧版响应，或逐项结果与提交数量不符，都无法确认这批操作的结果。
export function isBatchResponse(value: unknown, size?: number): value is { items: BatchResult<unknown>[] } {
  if (!value || typeof value !== 'object' || !('items' in value) || !Array.isArray(value.items))
    return false
  if (size !== undefined && value.items.length !== size)
    return false
  return value.items.every((item: unknown) => {
    if (!item || typeof item !== 'object' || !('status' in item))
      return false
    return item.status === 'skipped'
      || (item.status === 'failed' && 'problem' in item && isApiProblem(item.problem))
      || (item.status === 'succeeded' && 'data' in item && item.data != null)
  })
}
