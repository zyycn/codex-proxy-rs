import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export interface RequestProfilePreview {
  source: 'global' | 'override'
  userAgent: string
  versionSource: 'official' | 'custom'
  verifiedAt: string | null
  verifiedAtDisplay: string | null
  checkedAt: string | null
  checkedAtDisplay: string | null
  error: string | null
  versionLag?: number | null
}

export type PassthroughConfiguration = Record<'mode', 'passthrough'>

// 各平台使用具名接口描述配置，通过映射保留已知字段并兼容 JSON 对象。
export type ProfileChoice<Selection> = { [Key in keyof Selection]: Selection[Key] } | PassthroughConfiguration

export interface RequestProfileOptions<Selection> {
  globalConfiguration: ProfileChoice<Selection>
  passthroughConfiguration?: PassthroughConfiguration
}

export interface PassthroughProfilePreview {
  source: 'global' | 'override'
  versionSource: 'passthrough'
  userAgent: null
}

export function getRequestProfileOptions<Options>(provider: Contract.ClientProfileOptionsPath['provider'], options?: RequestOptions) {
  return request<Contract.ClientProfileOptionsResponse & Options>({
    ...adminRoutes.client_profile_options({ provider }),
    ...options,
  })
}

export function previewRequestProfile<Preview>(provider: Contract.PreviewClientProfilePath['provider'], data: Contract.PreviewClientProfileBody, options?: RequestOptions) {
  return request<Contract.PreviewClientProfileResponse & Preview>({
    ...adminRoutes.preview_client_profile({ provider }),
    data,
    ...options,
  })
}
