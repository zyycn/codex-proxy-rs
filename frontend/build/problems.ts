import { readFileSync } from 'node:fs'
import { problems } from '../src/api/types/problemCatalog.ts'
import { localeOptions } from '../src/i18n/locale.ts'

type ErrorMessages = Record<string, Record<string, unknown>>

const expected = new Map<string, string[]>()
for (const [path, [, params]] of Object.entries(problems)) {
  const key = path === '/problems/validation'
    ? 'validation/summary'
    : path.slice('/problems/'.length)
  if (!path.startsWith('/problems/') || !/^[a-z0-9-]+\/[a-z0-9-]+$/.test(key) || expected.has(key))
    throw new Error(`Invalid problem type: ${path}`)
  expected.set(key, Object.keys(params ?? {}))
}

for (const { value: locale } of localeOptions) {
  const path = new URL(`../src/i18n/locales/${locale}/errors.json`, import.meta.url)
  const { errors }: { errors: ErrorMessages } = JSON.parse(readFileSync(path, 'utf8'))
  const missing = new Map(expected)
  for (const [domain, messages] of Object.entries(errors)) {
    for (const [name, message] of Object.entries(messages)) {
      const key = `${domain}/${name}`
      const required = missing.get(key)
      if (!required || typeof message !== 'string' || !message.trim())
        throw new Error(`${locale}: unknown or empty translation ${key}`)
      missing.delete(key)
      const params = new Set(Array.from(message.matchAll(/\{([^{}]+)\}/g), match => match[1]))
      if (params.size !== required.length || required.some(param => !params.has(param)))
        throw new Error(`${locale}: ${key} requires [${required.join(', ')}]`)
    }
  }
  if (missing.size)
    throw new Error(`${locale}: missing translations ${Array.from(missing.keys()).join(', ')}`)
}
