import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type AccountDevices = Contract.GetAccountDevicesResponse
export type AccountDevice = AccountDevices['devices'][number]
export type DeviceSignOut = Contract.SignOutScope
export type DeviceSignOutResult = Contract.SignOutAccountDevicesResponse

export function getAccountDevices(params: Contract.GetAccountDevicesQuery, options: RequestOptions = {}) {
  return request<AccountDevices>({
    ...adminRoutes.get_account_devices,
    params,
    ...options,
  })
}

export function signOutAccountDevices(data: Contract.SignOutAccountDevicesBody, options: RequestOptions = {}) {
  return request<DeviceSignOutResult>({
    ...adminRoutes.sign_out_account_devices,
    data,
    timeout: 0,
    ...options,
  })
}
