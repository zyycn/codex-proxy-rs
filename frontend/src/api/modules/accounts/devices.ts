import type { RequestOptions } from '../../request'
import type { ApiProblem } from '../../types/problem'
import type { AccountIdParam } from './types'
import request from '../../request'

export interface AccountDevice {
  id: string
  name: string
  platform: string
  apps: string[]
  current: boolean
  credentialSession: boolean
  trusted: boolean
  canSignOut: boolean
  location: string
  signedInAt: string | null
  signedInAtDisplay: string | null
}

export interface AccountDevices {
  version: string
  devices: AccountDevice[]
  checkedAt: string
  checkedAtDisplay: string
}

export type DeviceSignOut = { scope: 'one', deviceId: string } | { scope: 'all', confirmed: true }

export interface DeviceSignOutResult {
  completed: number
  allRequested: boolean
  problem: ApiProblem | null
}

export function getAccountDevices(params: AccountIdParam, options: RequestOptions = {}) {
  return request<AccountDevices>({
    url: '/api/admin/accounts/devices',
    method: 'GET',
    params,
    ...options,
  })
}

export function signOutAccountDevices(data: AccountIdParam & { version: string } & DeviceSignOut, options: RequestOptions = {}) {
  return request<DeviceSignOutResult>({
    url: '/api/admin/accounts/devices/sign-out',
    method: 'POST',
    data,
    timeout: 0,
    ...options,
  })
}
