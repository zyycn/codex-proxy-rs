import { problems } from '../../generated/problems'

type Catalog = typeof problems
type Path = keyof Catalog
type Rule = Extract<Path, `/problems/validation/${string}`>
type Kind = Exclude<Path, Rule>
type Params<P extends Path> = Catalog[P] extends readonly [number, infer Fields, ...unknown[]]
  ? keyof Fields extends never
    ? unknown
    : { params: { [Name in keyof Fields]: Fields[Name] extends 'number' ? number : string } }
  : unknown

export type FieldViolation = {
  [P in Rule]: { type: P, pointer: string } & Params<P>
}[Rule]

export type ApiProblem = {
  [P in Kind]: { type: P, status: Catalog[P][0], title: string } & Params<P>
    & (P extends '/problems/validation' ? { errors: FieldViolation[] } : unknown)
    & (Catalog[P] extends readonly [number, unknown, 'unknown'] ? { outcome: 'unknown' } : unknown)
}[Kind]

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value)
}

// 先验证完整路径和具名参数，再允许响应驱动本地化或会话处理
function validParameters(value: Record<string, unknown>): value is Record<string, unknown> & { type: Path } {
  const { type, params } = value
  if (typeof type !== 'string' || !Object.hasOwn(problems, type))
    return false
  const [, fields] = problems[type as Path]
  if (!fields || !Object.keys(fields).length)
    return params === undefined
  if (!record(params) || Object.keys(params).length !== Object.keys(fields).length)
    return false
  return Object.entries(fields).every(([key, kind]) => kind === 'number'
    ? Number.isSafeInteger(params[key]) && Number(params[key]) >= 0
    : typeof params[key] === 'string')
}

function isFieldViolation(value: unknown): value is FieldViolation {
  return record(value) && validParameters(value) && value.type.startsWith('/problems/validation/')
    && typeof value.pointer === 'string' && value.pointer.startsWith('/')
}

export function isApiProblem(value: unknown): value is ApiProblem {
  if (!record(value) || !validParameters(value) || value.type.startsWith('/problems/validation/'))
    return false
  const [status, , outcome] = problems[value.type]
  if (value.status !== status || typeof value.title !== 'string' || value.outcome !== outcome)
    return false
  return value.type !== '/problems/validation'
    || (Array.isArray(value.errors) && value.errors.length > 0 && value.errors.every(isFieldViolation))
}
