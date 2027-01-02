import { cloneDeep, isEqual, isPlainObject } from 'es-toolkit'

export interface SettingsChange {
  path: string
  original: unknown
  draft: unknown
  latest: unknown
  source: 'draft' | 'latest' | 'both' | 'conflict'
}

// 只对有独立字段语义的对象逐层比较。规则列表、单个平台的身份和请求国家模式必须整体选择。
export function compareSettings<T extends Record<string, unknown>>(original: T, draft: T, latest: T) {
  const changes: SettingsChange[] = []
  const merged = cloneDeep(latest)
  const conflicts = new Map<string, () => void>()

  function compare(before: Record<string, unknown>, local: Record<string, unknown>, remote: Record<string, unknown>, prefix = '') {
    for (const key of new Set([
      ...Object.keys(before),
      ...Object.keys(local),
      ...Object.keys(remote),
    ])) {
      const path = prefix + key
      if (path === 'configRevision')
        continue
      const base = before[key]
      const mine = local[key]
      const current = remote[key]
      const edited = !isEqual(mine, base)
      const changed = !isEqual(current, base)
      if (!edited && !changed)
        continue
      if (prefix !== 'providerRequestProfiles.' && path !== 'openaiRequestSettings.requestCountry'
        && isPlainObject(base) && isPlainObject(mine) && isPlainObject(current)) {
        compare(base, mine, current, `${path}.`)
        continue
      }

      const useDraft = () => {
        if (Object.hasOwn(local, key))
          remote[key] = cloneDeep(mine)
        else
          delete remote[key]
      }
      const item: SettingsChange = {
        path,
        original: base,
        draft: mine,
        latest: current,
        source: 'latest',
      }
      if (!changed) {
        item.source = 'draft'
        useDraft()
      }
      else if (edited) {
        if (isEqual(current, mine)) {
          item.source = 'both'
        }
        else {
          item.source = 'conflict'
          conflicts.set(path, useDraft)
        }
      }
      changes.push(item)
    }
  }

  compare(original, draft, merged)
  return {
    changes,
    resolve(choices: Readonly<Record<string, string>>) {
      for (const [path, useDraft] of conflicts) {
        if (choices[path] === 'draft')
          useDraft()
        else if (choices[path] !== 'latest')
          return
      }
      return merged
    },
  }
}
