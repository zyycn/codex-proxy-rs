import type { SystemRestartPlan, SystemUpdateChannel, SystemUpdateEvent, SystemUpdatePolicy, SystemUpdateStatus } from '@/api'
import { createSharedComposable, until, useEventSource, useTimeoutPoll } from '@vueuse/core'
import { delay } from 'es-toolkit'
import { computed, onScopeDispose, shallowRef, watch } from 'vue'

import {
  getSystemUpdateDetail,
  getSystemUpdateStatus,
  getSystemVersion,
  performSystemUpdate,
  restartSystem,
  systemUpdateEvents,
} from '@/api'
import { ApiError } from '@/api/request'
import { t } from '@/i18n'
import { errorMessage } from '@/utils/operation'

const maxUpdateLogs = 200
const updateEventReadyTimeoutMs = 3_000
const restartReadyTimeoutMs = 60_000
const restartProbeTimeoutMs = 2_000
const restartReadyPollIntervalMs = 500
const updateStatusPollIntervalMs = 1_000
const updateStatusTimeoutMs = 5_000

// 单一更新阶段状态机：互斥的操作态无法被类型同时表达。
type SystemUpdatePhase
  = | { kind: 'idle' }
    | { kind: 'loading' }
    | { kind: 'checking' }
    | { kind: 'changing_channel' }
    | { kind: 'ready' }
    | { kind: 'updating' }
    | { kind: 'restart_required' }
    | { kind: 'restarting' }
    | { kind: 'failed' }

const UPDATE_BUSY_PHASES = new Set<SystemUpdatePhase['kind']>([
  'loading',
  'checking',
  'changing_channel',
  'updating',
  'restarting',
])

// 侧栏和弹窗共享当前管理布局的更新状态，关闭弹窗不停止后台进度跟踪
export const useSystemUpdate = createSharedComposable(() => {
  const controller = new AbortController()
  const { signal } = controller
  const version = shallowRef<Awaited<ReturnType<typeof getSystemVersion>> | null>(null)
  const updateInfo = shallowRef<Awaited<ReturnType<typeof getSystemUpdateDetail>> | null>(null)
  const phase = shallowRef<SystemUpdatePhase>({ kind: 'idle' })
  const updateError = shallowRef('')
  const statusAvailable = shallowRef(false)
  const policy = shallowRef<SystemUpdatePolicy | null>(null)
  const updateLogs = shallowRef<SystemUpdateEvent[]>([])
  const updateStreamError = shallowRef('')
  const updateStatus = shallowRef<SystemUpdateStatus | null>(null)
  const {
    data: updateEventMessage,
    status: updateEventStatus,
    error: updateEventError,
    eventSource: updateEventSource,
    open: openUpdateEventSource,
    close: closeUpdateEventSource,
  } = useEventSource(systemUpdateEvents.url, [systemUpdateEvents.event], {
    autoConnect: false,
    immediate: false,
    withCredentials: true,
    serializer: {
      read: raw => ({ raw }),
    },
  })

  let loadVersionPromise: ReturnType<typeof getSystemVersion> | undefined
  let loadSystemPromise: Promise<void> | undefined
  let statusRequest: Promise<void> | undefined
  let statusGeneration = 0
  let detailGeneration = 0
  let runningSummaryGeneration = 0
  let submitting = false
  let activeOperationId: string | null = null
  let unconfirmedPreviousId: string | null | undefined
  const statusPoll = useTimeoutPoll(refreshUpdateStatus, updateStatusPollIntervalMs, { immediate: false })
  const updateStreaming = computed(() => updateEventStatus.value === 'OPEN')

  onScopeDispose(() => {
    controller.abort()
    statusPoll.pause()
    closeUpdateEventSource()
  })

  const phaseKind = computed(() => phase.value.kind)
  const loading = computed(() => phaseKind.value === 'loading')
  const checking = computed(() => phaseKind.value === 'checking')
  const changingChannel = computed(() => phaseKind.value === 'changing_channel')
  const updating = computed(() => phaseKind.value === 'updating')
  const restarting = computed(() => phaseKind.value === 'restarting')
  const lastFailedOperation = computed(() => {
    const operation = updateStatus.value?.operation
    return operation?.status === 'failed' && !updateError.value && !UPDATE_BUSY_PHASES.has(phaseKind.value)
      ? operation
      : null
  })

  const needRestart = computed(() => Boolean(updateStatus.value?.needRestart))
  const pendingVersion = computed(() => needRestart.value
    ? normalizeSystemVersion(updateStatus.value?.currentVersion)
    : '')
  const canRestart = computed(() => version.value?.restartSupported === true
    && statusAvailable.value && !UPDATE_BUSY_PHASES.has(phaseKind.value))
  const selectedChannel = computed(() => policy.value?.channel ?? 'stable')
  const availableChannels = computed(() => policy.value?.availableChannels ?? [])
  const canChangeChannel = computed(() => availableChannels.value.length > 1
    && Boolean(updateInfo.value) && !updateInfo.value?.unsupportedReason
    && statusAvailable.value && !needRestart.value && !UPDATE_BUSY_PHASES.has(phaseKind.value))
  const clustered = computed(() => version.value?.deploymentMode === 'cluster')
  const hasUpdate = computed(() => !clustered.value && Boolean(version.value?.hasUpdate))
  const hasCandidateUpdate = computed(() => Boolean(updateInfo.value?.hasUpdate))
  const canUpdate = computed(
    () =>
      hasCandidateUpdate.value
      && statusAvailable.value
      && updateInfo.value?.policy.channel === selectedChannel.value
      && Boolean(updateInfo.value?.updateSupported)
      && !needRestart.value
      && !UPDATE_BUSY_PHASES.has(phaseKind.value),
  )

  function setPhase(next: SystemUpdatePhase) {
    phase.value = next
  }

  function resetUpdateResult() {
    updateError.value = ''
    activeOperationId = null
  }

  function appendUpdateLog(log: SystemUpdateEvent) {
    const logs = updateLogs.value.filter(item => item.id !== log.id)
    updateLogs.value = [...logs, log].slice(-maxUpdateLogs)
  }

  function clearUpdateLogs() {
    updateLogs.value = []
    updateStreamError.value = ''
  }

  watch(updateStreaming, (connected) => {
    if (connected)
      updateStreamError.value = ''
  })

  watch(updateEventError, (error) => {
    if (error)
      updateStreamError.value = t('systemUpdate.logs.disconnected')
  })

  watch(updateEventMessage, (message) => {
    if (!message?.raw)
      return
    try {
      const event = JSON.parse(message.raw) as SystemUpdateEvent
      if (activeOperationId && event.operationId !== activeOperationId)
        return
      appendUpdateLog(event)
      if (event.terminal && !submitting)
        void refreshUpdateStatus()
    }
    catch {
      updateStreamError.value = t('systemUpdate.logs.parseFailed')
    }
  })

  async function connectUpdateEvents(force = false) {
    if (signal.aborted)
      return false
    if (force) {
      closeUpdateEventSource()
    }
    else if (updateEventSource.value) {
      return updateEventStatus.value === 'OPEN'
    }

    updateStreamError.value = ''
    openUpdateEventSource()
    if (!updateEventSource.value) {
      updateStreamError.value = t('systemUpdate.logs.unsupported')
      return false
    }

    if (updateEventStatus.value !== 'OPEN') {
      await until(updateEventStatus).toBe('OPEN', {
        timeout: updateEventReadyTimeoutMs,
      })
    }
    const connected = updateEventStatus.value === 'OPEN'
    if (!connected && !signal.aborted)
      updateStreamError.value = t('systemUpdate.logs.timeout')
    return connected
  }

  function applyUpdateStatus(status: SystemUpdateStatus) {
    const operation = status.operation
    const confirmingOperation = unconfirmedPreviousId !== undefined
    statusAvailable.value = true
    updateStatus.value = status
    if (unconfirmedPreviousId !== undefined && operation.operationId === unconfirmedPreviousId) {
      unconfirmedPreviousId = undefined
      updateError.value = t('systemUpdate.errors.unconfirmed')
      setPhase({ kind: 'ready' })
      statusPoll.pause()
      closeUpdateEventSource()
      return
    }
    unconfirmedPreviousId = undefined
    // 只跟踪本次提交或仍在运行的任务，持久化终态属于历史，不代表当前安装异常。
    if (operation.status === 'running' || confirmingOperation)
      activeOperationId = operation.operationId
    updateError.value = ''
    if (operation.status === 'running') {
      setPhase({ kind: 'updating' })
      if (!statusPoll.isActive.value)
        statusPoll.resume()
      void connectUpdateEvents()
      return
    }
    statusPoll.pause()
    closeUpdateEventSource()
    if (operation.status === 'failed' && activeOperationId && operation.operationId === activeOperationId) {
      updateInfo.value = null
      updateError.value = operation.error || operation.message || t('systemUpdate.errors.updateFailed')
    }
    if (!['loading', 'checking', 'changing_channel'].includes(phaseKind.value))
      settlePhase()
  }

  async function refreshUpdateStatus() {
    if (signal.aborted || submitting || restarting.value)
      return
    if (statusRequest)
      return statusRequest
    const generation = statusGeneration
    statusRequest = (async () => {
      try {
        const status = await getSystemUpdateStatus({ signal, silent: true, timeout: updateStatusTimeoutMs })
        if (signal.aborted || generation !== statusGeneration)
          return
        updateStreamError.value = ''
        applyUpdateStatus(status)
      }
      catch (error: unknown) {
        if (signal.aborted || generation !== statusGeneration)
          return
        statusAvailable.value = false
        const nonRetryable = error instanceof ApiError && error.status >= 400 && error.status < 500 && error.status !== 408 && error.status !== 429
        if (nonRetryable || (!updating.value && unconfirmedPreviousId === undefined)) {
          statusPoll.pause()
          closeUpdateEventSource()
          updateError.value = errorMessage(error)
          setPhase({ kind: 'failed' })
          return
        }
        // 传输失败不能证明任务失败，保留忙碌态，恢复连接后重新核对持久化结果。
        updateStreamError.value = t('systemUpdate.status.retrying')
        setPhase({ kind: 'updating' })
        if (!statusPoll.isActive.value)
          statusPoll.resume()
      }
      finally {
        statusRequest = undefined
      }
    })()
    return statusRequest
  }

  function settlePhase() {
    setPhase(needRestart.value
      ? { kind: 'restart_required' }
      : updateError.value
        ? { kind: 'failed' }
        : { kind: 'ready' })
  }

  async function loadDetail(refresh: boolean, generation: number, channel?: SystemUpdateChannel) {
    const detail = await getSystemUpdateDetail({ refresh, channel }, { signal }).catch((error: unknown) => {
      if (generation === detailGeneration)
        updateInfo.value = null
      throw error
    })
    if (generation !== detailGeneration)
      return
    updateInfo.value = detail
    policy.value = detail.policy
    if (!version.value)
      await loadVersion()
    if (generation !== detailGeneration)
      return
    applyRunningSummary(detail)
  }

  function applyRunningSummary(detail: Awaited<ReturnType<typeof getSystemUpdateDetail>>) {
    if (!version.value || version.value.updateChannel !== detail.policy.channel)
      return
    runningSummaryGeneration++
    version.value = {
      ...version.value,
      latestVersion: detail.latestVersion,
      hasUpdate: detail.hasUpdate,
      updateCached: detail.cached,
      updateWarning: detail.warning,
    }
  }

  async function loadSidebarVersion() {
    const generation = runningSummaryGeneration
    const local = await loadVersion()
    if (clustered.value || local.updateCached || generation !== runningSummaryGeneration)
      return
    const detail = await getSystemUpdateDetail({ summaryOnly: true }, { signal, silent: true })
    // 弹窗已写入运行通道的新结果时，迟到的侧栏请求不再覆盖
    if (generation === runningSummaryGeneration)
      applyRunningSummary(detail)
  }

  async function loadSystem(refresh = false) {
    if (loadSystemPromise)
      return loadSystemPromise
    if (updating.value || restarting.value)
      return

    const generation = ++detailGeneration
    resetUpdateResult()
    setPhase({ kind: 'loading' })
    loadSystemPromise = (async () => {
      await Promise.all([
        loadVersion(),
        refreshUpdateStatus(),
        loadDetail(refresh, generation),
      ])
    })()

    try {
      await loadSystemPromise
    }
    finally {
      if (phaseKind.value === 'loading')
        settlePhase()
      loadSystemPromise = undefined
    }
  }

  async function loadVersion() {
    if (loadVersionPromise)
      return loadVersionPromise

    const generation = runningSummaryGeneration
    loadVersionPromise = getSystemVersion({ signal, silent: true })
    try {
      const versionData = await loadVersionPromise
      if (generation === runningSummaryGeneration)
        version.value = versionData
      return versionData
    }
    finally {
      loadVersionPromise = undefined
    }
  }

  async function checkUpdates(refresh = true) {
    if (UPDATE_BUSY_PHASES.has(phaseKind.value))
      return updateInfo.value

    const generation = ++detailGeneration
    setPhase({ kind: 'checking' })
    resetUpdateResult()
    try {
      await loadDetail(refresh, generation, selectedChannel.value)
      if (generation !== detailGeneration)
        return
      await refreshUpdateStatus()
      return updateInfo.value
    }
    finally {
      if (generation === detailGeneration && phaseKind.value === 'checking')
        settlePhase()
    }
  }

  async function changeChannel(channel: SystemUpdateChannel) {
    if (!canChangeChannel.value || channel === selectedChannel.value)
      return
    const generation = ++detailGeneration
    setPhase({ kind: 'changing_channel' })
    resetUpdateResult()
    try {
      if (policy.value)
        policy.value = { ...policy.value, channel }
      // 选择只影响本次检查，重新打开时恢复运行通道；旧候选不能用于新通道下载。
      await loadDetail(false, generation, channel)
      if (generation !== detailGeneration)
        return
      await refreshUpdateStatus()
    }
    catch (error: unknown) {
      if (generation !== detailGeneration)
        return
      if (updateInfo.value?.policy.channel !== selectedChannel.value)
        updateInfo.value = null
      updateError.value = errorMessage(error)
      throw error
    }
    finally {
      if (generation === detailGeneration && phaseKind.value === 'changing_channel')
        settlePhase()
    }
  }

  async function updateNow(targetVersion: string, channel: SystemUpdateChannel) {
    const confirmedTargetVersion = normalizeSystemVersion(targetVersion)
    if (!canUpdate.value || !confirmedTargetVersion || channel !== selectedChannel.value
      || confirmedTargetVersion !== normalizeSystemVersion(updateInfo.value?.latestVersion)) {
      return null
    }

    statusGeneration += 1
    submitting = true
    statusPoll.pause()
    unconfirmedPreviousId = undefined
    const previousId = updateStatus.value?.operation.operationId ?? null
    resetUpdateResult()
    clearUpdateLogs()
    setPhase({ kind: 'updating' })
    try {
      await connectUpdateEvents(true)
      if (signal.aborted)
        return null
      const result = await performSystemUpdate({ targetVersion: confirmedTargetVersion, channel }, { signal, silent: true })
      activeOperationId = result.operationId
      updateLogs.value = updateLogs.value.filter(event => event.operationId === result.operationId)
      return result
    }
    catch (error: unknown) {
      if (signal.aborted)
        return null
      if (error instanceof ApiError && (error.status === 0 || error.status >= 500 || error.status === 408)) {
        unconfirmedPreviousId = previousId
        updateStreamError.value = t('systemUpdate.status.confirmingStart')
        return null
      }
      if (error instanceof ApiError && error.status === 409)
        updateInfo.value = null
      updateError.value = errorMessage(error)
      setPhase({ kind: 'failed' })
      closeUpdateEventSource()
      throw error
    }
    finally {
      submitting = false
      if (!signal.aborted && updating.value) {
        statusPoll.resume()
        // 提交前的查询可能仍在返回，先丢弃旧代次结果，再读取本次任务。
        await statusRequest
        await refreshUpdateStatus()
      }
    }
  }

  async function waitForServiceAndReload(expectedVersion: string, previousInstanceId: string) {
    const deadline = Date.now() + restartReadyTimeoutMs

    while (Date.now() < deadline) {
      try {
        const readyVersion = await getSystemVersion({ signal, timeout: restartProbeTimeoutMs, silent: true })
        // 同版本重启时，旧实例仍可能响应探测，必须等到新实例接管
        if (readyVersion.instanceId && readyVersion.instanceId !== previousInstanceId
          && normalizeSystemVersion(readyVersion.version) === expectedVersion) {
          window.location.reload()
          return
        }
      }
      catch {
        // 进程切换期间短暂不可达，继续等待目标版本就绪。
      }

      const remainingMs = deadline - Date.now()
      if (remainingMs > 0) {
        await delay(Math.min(restartReadyPollIntervalMs, remainingMs), { signal })
      }
    }

    updateError.value = t('systemUpdate.errors.startTimeout', { version: expectedVersion })
    setPhase({ kind: 'failed' })
  }

  async function restartNow(confirmation: SystemRestartPlan) {
    if (!canRestart.value)
      return

    statusGeneration += 1
    statusPoll.pause()
    setPhase({ kind: 'restarting' })
    updateError.value = ''
    closeUpdateEventSource()

    try {
      // 提交前重新读取实例，避免页面缓存把此前发生的外部重启误判为本次完成
      const runningVersion = await getSystemVersion({ signal, timeout: restartProbeTimeoutMs, silent: true })
      const expectedVersion = normalizeSystemVersion(confirmation.targetVersion ?? runningVersion.version)
      if (!expectedVersion)
        throw new Error(t('systemUpdate.errors.activationTargetMissing'))

      try {
        await restartSystem({ confirmation }, { signal, silent: true })
      }
      catch (error: unknown) {
        // 仅在响应因进程退出而丢失时继续探测，不重试重启请求
        if (signal.aborted || !(error instanceof ApiError) || error.status > 0)
          throw error
      }

      await waitForServiceAndReload(expectedVersion, runningVersion.instanceId)
    }
    catch (error: unknown) {
      setPhase({ kind: 'failed' })
      updateError.value = errorMessage(error)
      throw error
    }
  }

  return {
    version,
    updateInfo,
    loading,
    checking,
    changingChannel,
    selectedChannel,
    availableChannels,
    canChangeChannel,
    updating,
    restarting,
    updateError,
    lastFailedOperation,
    needRestart,
    pendingVersion,
    updateLogs,
    updateStreaming,
    updateStreamError,
    clustered,
    hasUpdate,
    hasCandidateUpdate,
    canUpdate,
    canRestart,
    loadSidebarVersion,
    loadSystem,
    checkUpdates,
    changeChannel,
    updateNow,
    restartNow,
  }
})

export function normalizeSystemVersion(value: unknown) {
  return String(value ?? '')
    .trim()
    .replace(/^v/i, '')
}
