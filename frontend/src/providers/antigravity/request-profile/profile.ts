import type { RequestProfileOptions, RequestProfilePreview } from '@/api'

export interface ProfileSelection {
  client: 'desktop' | 'cli'
  platform: 'macos' | 'linux' | 'windows'
  versionMode: 'latest' | 'fixed'
  clientVersion: string | null
  arch: string | null
  systemPrompt?: string | null
}

export interface ProfileOptions extends RequestProfileOptions<ProfileSelection> {
  defaults: ProfileSelection
  presets: {
    configuration: ProfileSelection
    automaticAvailable: boolean
    reason: string | null
  }[]
}

export interface ProfilePreview extends RequestProfilePreview {
  configuration: ProfileSelection
  product: string
  osType: string
  arch: string
  clientVersion: string
}
