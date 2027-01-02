import type * as Contract from '../generated/admin'
import { adminRoutes } from '../generated/admin'
import request from '../request'

export type AuthSession = Contract.LoginResponse
export type LoginParam = Contract.LoginBody
export type AuthStatusResponse = Contract.SessionStatusResponse

let pendingMutation: Promise<unknown> = Promise.resolve()

// Cookie 写入由浏览器完成，跨标签页串行认证操作以免晚到的续期覆盖登录或退出
function withSessionLock<T>(operation: () => Promise<T>): Promise<T> {
  const run = () => navigator.locks
    ? navigator.locks.request('cpr-session', operation)
    : operation()
  const result = pendingMutation.then(run, run)
  pendingMutation = result.catch(() => {})
  return result
}

export function login(data: LoginParam) {
  return withSessionLock(() => request<AuthSession>({
    ...adminRoutes.login,
    data,
    skipSessionRecovery: true,
  }))
}

export function getAuthStatus() {
  return request<AuthStatusResponse>({
    ...adminRoutes.session_status,
    skipSessionRecovery: true,
    silent: true,
    timeout: 10_000,
  })
}

export function refreshAuthSession() {
  return withSessionLock(() => request<Contract.RefreshSessionResponse>({
    ...adminRoutes.refresh_session,
    skipSessionRecovery: true,
    retry: true,
    silent: true,
    timeout: 10_000,
  }))
}

export function logout() {
  return withSessionLock(() => request<void>({
    ...adminRoutes.logout,
    skipSessionRecovery: true,
  }))
}

export function changeAdminPassword(data: Contract.ChangePasswordBody) {
  return withSessionLock(() => request<void>({
    ...adminRoutes.change_password,
    data,
    skipSessionRecovery: true,
  }))
}
