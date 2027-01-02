import type { RuntimeSettings } from '@/api'
import { isEqual } from 'es-toolkit'

type ProviderSettings = RuntimeSettings['providerSettings']

function strings(value: unknown): string[] {
  return Array.isArray(value) && value.every(item => typeof item === 'string')
    ? value
    : []
}

export function providerSettingsDraft({ openai, antigravity }: ProviderSettings) {
  const cron = antigravity?.warmupCron
  return {
    openai: {
      warmupPrompts: strings(openai?.warmupPrompts),
    },
    antigravity: {
      backgroundRefresh: antigravity?.backgroundRefresh !== false,
      warmupEnabled: antigravity?.warmupEnabled === true,
      warmupCron: typeof cron === 'string' && cron
        ? cron.split(';')
        : [],
      warmupModels: strings(antigravity?.warmupModels),
      warmupPrompts: strings(antigravity?.warmupPrompts),
    },
  }
}

export function validWarmupPrompts(prompts: string[]) {
  return prompts.length <= 16 && prompts.every(prompt => prompt === prompt.trim() && /^\P{Cc}{1,256}$/u.test(prompt))
}

type Draft = ReturnType<typeof providerSettingsDraft>

// 更新按平台整体替换，保留同一平台的其他设置，省略未改动的平台。
export function providerSettingsChanges(saved: Draft, current: Draft) {
  const changes: ProviderSettings = {}
  if (!isEqual(saved.openai, current.openai))
    changes.openai = current.openai
  if (!isEqual(saved.antigravity, current.antigravity)) {
    changes.antigravity = {
      ...current.antigravity,
      warmupCron: current.antigravity.warmupCron.join(';'),
    }
  }
  return changes
}
