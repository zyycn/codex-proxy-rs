import { execFileSync } from 'node:child_process'
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import process from 'node:process'
import { pluginTs, resolverTs } from '@kubb/plugin-ts'
import { createKubb } from 'kubb'

const root = resolve(import.meta.dirname, '..')
const output = 'src/api/generated'
const banner = '// 由 pnpm --dir frontend contract:generate 生成，请勿手动编辑'

interface Variant {
  properties: {
    type: { const: string }
    status?: { const: number }
    params?: { properties: Record<string, { type: 'integer' | 'string' }> }
    outcome?: { const: 'unknown' }
  }
}

function loadContract() {
  // CI 和镜像可复用 Rust 阶段的输出。本地直接读取 stdout，无需维护中间文件。
  const json = process.env.ADMIN_OPENAPI_PATH
    ? readFileSync(process.env.ADMIN_OPENAPI_PATH, 'utf8')
    : execFileSync('cargo', [
        'run',
        '--locked',
        '-p',
        'gateway-api',
        '--features',
        'openapi',
        '--example',
        'admin_openapi',
      ], {
        cwd: resolve(root, '../backend'),
        encoding: 'utf8',
        maxBuffer: 32 * 1024 * 1024,
        stdio: ['ignore', 'pipe', 'inherit'],
      })
  return JSON.parse(json) as {
    components: { schemas: Record<'Problem' | 'FieldViolation', { oneOf?: Variant[] }> }
    paths: Record<string, Record<string, { responses: Record<string, { headers?: unknown }> }>>
  }
}

// 用实际错误分支生成运行时清单，保留字段定位和参数约束，避免把每个分支内联到业务类型。
function problemCatalog(schemas: ReturnType<typeof loadContract>['components']['schemas']) {
  const problems = new Map<string, unknown[]>()
  for (const schema of [schemas.Problem, schemas.FieldViolation]) {
    if (!schema.oneOf?.length)
      throw new Error('缺少管理端错误目录')
    for (const { properties } of schema.oneOf) {
      const path = properties.type.const
      if (problems.has(path))
        throw new Error(`重复的管理端错误类型 ${path}`)
      const status = properties.status?.const ?? problems.get('/problems/validation')?.[0]
      if (typeof status !== 'number')
        throw new TypeError(`错误类型缺少状态码 ${path}`)
      const rule: unknown[] = [status]
      if (properties.params || properties.outcome) {
        rule.push(Object.fromEntries(Object.entries(properties.params?.properties ?? {})
          .map(([name, spec]) => [
            name,
            spec.type === 'integer'
              ? 'number'
              : spec.type,
          ])))
      }
      if (properties.outcome)
        rule.push(properties.outcome.const)
      problems.set(path, rule)
    }
    delete schema.oneOf
  }
  return `${banner}\nexport const problems = ${JSON.stringify(Object.fromEntries(problems), null, 2)} as const\n`
}

function route(method: string, path: string, pathType?: string) {
  const fixed = `method: ${JSON.stringify(method)}`
  if (!pathType)
    return `{ ${fixed}, url: ${JSON.stringify(path)} }`

  const url = path.split('/').map((segment) => {
    if (!segment.startsWith('{'))
      return JSON.stringify(segment)
    const name = /^\{(\w+)\}$/.exec(segment)?.[1]
    if (!name)
      throw new Error(`不支持的路径模板 ${path}`)
    return name === 'path'
      ? 'params.path.split("/").map(encodeURIComponent).join("/")'
      : `encodeURIComponent(params.${name})`
  })
  return `(params: ${pathType}) => ({ ${fixed}, url: [${url.join(', ')}].join("/") } as const)`
}

function emit(name: string, text: string) {
  const path = resolve(root, output, name)
  if (existsSync(path) && readFileSync(path, 'utf8') === text)
    return
  if (process.argv.includes('--check'))
    throw new Error(`请运行 pnpm --dir frontend contract:generate 更新 ${name}`)
  mkdirSync(resolve(root, output), { recursive: true })
  writeFileSync(path, text)
}

async function generateContract() {
  const contract = loadContract()
  const problems = problemCatalog(contract.components.schemas)
  // Axios 插件统一处理响应头和错误，调用方只拿到成功正文。
  for (const path of Object.values(contract.paths)) {
    for (const operation of Object.values(path)) {
      for (const [status, response] of Object.entries(operation.responses)) {
        if (status.startsWith('2'))
          delete response.headers
        else
          delete operation.responses[status]
      }
    }
  }
  const { diagnostics, files, input } = await createKubb({
    root,
    input: contract,
    output: { path: output, write: false, clean: false },
    plugins: [
      pluginTs({
        output: { path: 'admin.ts', banner },
        enum: { type: 'literal' },
        operations: 'export',
        // JSON.parse 将 int64 读为 number。
        printer: {
          nodes: {
            bigint: () => 'number',
          },
        },
      }),
    ],
  }).generate({ lockfile: false })

  const errors = diagnostics.filter(d => d.severity === 'error')
  if (errors.length)
    throw new Error(errors.map(d => d.message).join('\n'))
  if (files.length !== 1 || !files[0]?.text || !input?.operations.length)
    throw new Error('Kubb 未生成完整的管理端类型文件')

  const ids = new Set<string>()
  const routes = input.operations.map((op) => {
    if (!op.operationId || ids.has(op.operationId) || !op.path || !op.method)
      throw new Error(`管理端操作缺少唯一标识、方法或路径 ${op.operationId}`)
    ids.add(op.operationId)
    const param = op.parameters.find(p => p.in === 'path')
    const pathType = param
      ? resolverTs.param.path(op, param)
      : undefined
    if (!!pathType !== op.path.includes('{'))
      throw new Error(`路径参数与模板不一致 ${op.path}`)
    return `  ${JSON.stringify(op.operationId)}: ${route(op.method, op.path, pathType)},`
  })
  emit('admin.ts', `${files[0].text.trimEnd()}\n\nexport const adminRoutes = {\n${routes.join('\n')}\n} as const\n`)
  emit('problems.ts', problems)
}

void generateContract()
