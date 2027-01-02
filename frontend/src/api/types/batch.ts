import type { ApiProblem } from './problem'

export type BatchResult<T>
  = | { status: 'succeeded', data: T }
    | { status: 'failed', problem: ApiProblem }
    | { status: 'skipped' }
