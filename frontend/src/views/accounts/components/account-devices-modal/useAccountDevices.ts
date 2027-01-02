import type { Ref } from 'vue'
import type { AccountDevices, DeviceSignOut } from '@/api'
import { shallowRef, watch } from 'vue'
import { getAccountDevices, signOutAccountDevices } from '@/api'
import { ApiError, problemMessage } from '@/api/request'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification, notificationMessage } from '@/plugins/notification'

export function useAccountDevices(accountId: Ref<string>, open: Ref<boolean>, onSignedOutAll: () => void) {
  const devices = shallowRef<AccountDevices | null>(null)
  const request = useRequestState()
  const action = useRequestState()
  const confirmAll = shallowRef(false)

  async function load() {
    if (!open.value || request.loading.value)
      return
    const version = request.start()
    try {
      const result = await getAccountDevices({ accountId: accountId.value }, { signal: request.signal, silent: true })
      if (request.isCurrent(version))
        devices.value = result
    }
    catch (cause) {
      request.fail(version, cause)
      if (request.isCurrent(version))
        devices.value = null
    }
    finally {
      request.finish(version)
    }
  }

  async function signOut(operation: DeviceSignOut) {
    if (!open.value || !devices.value || action.loading.value || request.loading.value)
      return
    const version = action.start()
    confirmAll.value = false
    try {
      const result = await signOutAccountDevices({ accountId: accountId.value, version: devices.value.version, ...operation }, { signal: action.signal, silent: true })
      if (!action.isCurrent(version))
        return
      if (result.problem) {
        notification.warning({
          message: problemMessage(result.problem),
        })
      }
      else if (result.allRequested || result.completed === 1) {
        notification.success({
          message: result.allRequested
            ? t('accounts.devices.allRequested')
            : t('accounts.devices.completed'),
        })
      }
      if (result.allRequested) {
        open.value = false
        onSignedOutAll()
        return
      }
      if (result.problem?.type === '/problems/provider/device-credential-expired' || result.problem?.type === '/problems/provider/device-account-changed') {
        devices.value = null
        return
      }
      await load()
    }
    catch (cause) {
      action.fail(version, cause)
      if (action.isCurrent(version) && action.error.value) {
        notification.warning({
          message: cause instanceof ApiError && cause.status >= 400 && cause.status < 500 && cause.status !== 408
            ? action.error.value
            : notificationMessage(t('accounts.devices.requestUnconfirmed'), [action.error.value]),
        })
        devices.value = null
      }
    }
    finally {
      action.finish(version)
    }
  }

  watch([open, accountId], ([isOpen]) => {
    request.invalidate({ resetLoading: isOpen })
    action.invalidate({ resetLoading: isOpen })
    confirmAll.value = false
    if (!isOpen)
      return
    devices.value = null
    void load()
  }, { immediate: true })

  return {
    devices,
    loading: request.loading,
    error: request.error,
    busy: action.loading,
    confirmAll,
    load,
    signOut,
  }
}
