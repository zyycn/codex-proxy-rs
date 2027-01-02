import type { SettingsResponse, UpdateSettingsBody } from './generated/admin'

export type { RelativeTimeView, RequestLocation, ProxyLocationDetection as RequestLocationDetection } from './generated/admin'

// 账号管理
export * from './modules/accounts'

// Dashboard 聚合
export * from './modules/dashboard'

// 账号分组
export * from './modules/groups'

// Key 自助用量查询
export * from './modules/key-usage'

// API Keys 管理
export * from './modules/keys'

// 登录与会话
export * from './modules/login'

// 插件管理
export * from './modules/plugins'

// 代理管理
export * from './modules/proxies'

// 设置管理
export * from './modules/settings'

// 共享的请求配置按实际读写合同区分空值和省略
export type ProviderRequestProfiles = SettingsResponse['providerRequestProfiles']
export type ProviderRequestProfile = ProviderRequestProfiles[string]
export type ProviderRequestProfileUpdates = NonNullable<UpdateSettingsBody['providerRequestProfiles']>
// 使用记录
export * from './modules/usage'
