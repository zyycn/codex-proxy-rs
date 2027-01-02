import type { OutboundProxyRecord, OutboundProxyTest, ProxyDisabledPolicy } from '@/api'
import type { RequestOptions } from '@/api/request'
import { computed, onMounted, reactive, shallowRef, watch } from 'vue'
import { createProxy, getProxies, probeProxy, testProxy, updateProxy } from '@/api'
import { ApiError } from '@/api/request'
import { useAsyncAction } from '@/composables/useAsyncAction'
import { useIdSet } from '@/composables/useIdSet'
import { usePagedQuery } from '@/composables/usePagedQuery'
import { t } from '@/i18n'
import { notificationMessage, notification as ZNotification } from '@/plugins/notification'
import { normalizeRequestLocation } from '@/utils/location'
import { errorMessage } from '@/utils/operation'
import { proxyResultData, ProxyTestBusyError } from '../utils/batch'
import { useProxySearch } from './useProxySearch'

export function useProxies() {
  const search = shallowRef('')
  const query = usePagedQuery({
    tableId: 'proxies',
    initialPageSize: 20,
    load: (pagination, options) => getProxies({ ...pagination, search: search.value.trim() || undefined }, options),
  })
  const { resetSearch } = useProxySearch(search, query.reloadFromStart)
  const { items: proxies, loading } = query
  const pagination = computed(() => ({ currentPage: query.page.value, pageSize: query.pageSize.value, total: query.total.value }))
  const showForm = shallowRef(false)
  const editing = shallowRef<OutboundProxyRecord | null>(null)
  const form = reactive({
    name: '',
    proxyUrl: '',
    maxWebsocketConnections: '',
    customLocation: false,
    location: {
      country: '',
      region: '',
      city: '',
      timezone: '',
    },
  })
  const formTestResult = shallowRef<OutboundProxyTest | null>(null)
  const saveAction = useAsyncAction()
  const { loading: saving } = saveAction
  const testingIds = shallowRef(new Set<string>())
  const updating = useIdSet<string>()
  const updatingIds = updating.ids
  const showDisable = shallowRef(false)
  const pendingDisable = shallowRef<OutboundProxyRecord | null>(null)
  const disabledPolicy = shallowRef<ProxyDisabledPolicy>('deployment_default')
  const disabling = computed(() => pendingDisable.value !== null && updating.has(pendingDisable.value.id))
  const formTestAction = useAsyncAction()
  const locationAction = useAsyncAction()
  const detectingLocation = locationAction.loading
  const testingForm = computed(() => formTestAction.loading.value || detectingLocation.value || (editing.value !== null && testingIds.value.has(editing.value.id)))
  const testingConnection = computed(() => testingForm.value && !detectingLocation.value)

  function openForm(proxy: OutboundProxyRecord | null = null) {
    editing.value = proxy
    form.name = proxy?.name ?? ''
    form.proxyUrl = ''
    form.maxWebsocketConnections = proxy?.maxWebsocketConnections
      ? String(proxy.maxWebsocketConnections)
      : ''
    formTestResult.value = null
    const currentLocation = proxy?.autoLocation
      ? proxy.detectedLocation?.location ?? proxy.location
      : proxy?.location
    form.customLocation = currentLocation != null
    form.location = currentLocation
      ? { ...currentLocation }
      : {
          country: '',
          region: '',
          city: '',
          timezone: '',
        }
    showForm.value = true
  }

  async function testSavedProxies(targets: OutboundProxyRecord[], options: RequestOptions = {}) {
    if (targets.some(proxy => testingIds.value.has(proxy.id)))
      throw new ProxyTestBusyError(t('proxies.actions.testInProgress'))
    const commands = targets.map(({ id, revision }) => ({ id, revision, detectLocation: true }))
    const revisions = new Map(commands.map(({ id, revision }) => [id, revision]))
    testingIds.value = new Set([
      ...testingIds.value,
      ...revisions.keys(),
    ])
    try {
      const results = await testProxy(commands, options)
      const updated = new Map<string, OutboundProxyRecord>()
      for (const [index, result] of results.entries()) {
        if (result.status === 'succeeded' && result.data.id === commands[index]?.id)
          updated.set(result.data.id, result.data)
      }
      // 一次合并整页结果，迟到的测试不能覆盖后来编辑的版本。
      const currentResult = (row: OutboundProxyRecord) => row.revision === revisions.get(row.id)
        ? updated.get(row.id)
        : undefined
      proxies.value = proxies.value.map(row => currentResult(row) ?? row)
      const edited = editing.value && currentResult(editing.value)
      if (edited) {
        editing.value = edited
        formTestResult.value = edited.lastTest
      }
      return results
    }
    finally {
      testingIds.value = new Set([...testingIds.value].filter(id => !revisions.has(id)))
    }
  }

  async function checkProxy(proxy: OutboundProxyRecord) {
    if (testingIds.value.has(proxy.id))
      return
    try {
      const result = proxyResultData((await testSavedProxies([proxy]))[0])
      const test = result.lastTest
      if (!test?.success) {
        ZNotification.error({
          message: notificationMessage(t('proxies.actions.testFailed'), [result.name, test?.message || '']),
        })
      }
      else if (test.location.status === 'failed') {
        ZNotification.warning({
          message: notificationMessage(t('proxies.actions.connectedWithDetails'), [result.name, test.location.message]),
        })
      }
      else if (test.location.status === 'conflict') {
        ZNotification.warning({
          message: notificationMessage(t('proxies.actions.timeZoneMismatch'), [result.name]),
        })
      }
      else {
        ZNotification.success({
          message: t('proxies.actions.connected', { name: result.name }),
        })
      }
    }
    catch (error) {
      if (!(error instanceof ApiError)) {
        ZNotification.error({
          message: errorMessage(error, t('proxies.actions.testFailed')),
        })
      }
    }
    finally {
      await query.execute({ silent: true })
    }
  }

  async function testConnection() {
    if (saving.value || testingForm.value)
      return
    const proxyUrl = form.proxyUrl.trim()
    if (!proxyUrl && editing.value) {
      await checkProxy(editing.value)
      return
    }
    await formTestAction.run(async () => {
      // 新地址只做探测，保存前不修改代理及关联账号的连接配置。
      const result = await probeProxy({ proxyUrl, detectLocation: false })
      formTestResult.value = result
      if (!result.success) {
        ZNotification.error({
          message: notificationMessage(t('proxies.actions.testFailed'), [result.message]),
        })
      }
      else {
        ZNotification.success({
          message: t('proxies.actions.connectedInMs', { latencyMs: result.latencyMs }),
        })
      }
    })
  }

  async function detectLocation() {
    if (saving.value || testingForm.value)
      return
    const proxyUrl = form.proxyUrl.trim()
    await locationAction.run(async () => {
      let result: OutboundProxyTest | null
      if (proxyUrl) {
        // 新地址只解析草稿，不修改已保存代理或账号绑定。
        result = await probeProxy({ proxyUrl, detectLocation: true })
        formTestResult.value = result
      }
      else {
        if (!editing.value)
          return
        const updated = proxyResultData((await testSavedProxies([editing.value]))[0])
        await query.execute({ silent: true })
        if (editing.value !== updated)
          return
        result = updated.lastTest
      }
      if (!result?.success) {
        ZNotification.error({
          message: notificationMessage(t('proxies.actions.locationFailed'), result?.message
            ? [result.message]
            : []),
        })
        return
      }
      if (result.location.status === 'detected') {
        form.location = { ...result.location.location }
        form.customLocation = true
        ZNotification.success({
          message: t('proxies.actions.exitLocationFilledIn'),
        })
      }
      else if (result.location.status === 'conflict') {
        ZNotification.warning({
          message: notificationMessage(t('proxies.actions.timeZoneMismatch'), [
            t('proxies.editor.timeZoneMismatch'),
          ]),
        })
      }
      else if (result.location.status === 'failed') {
        ZNotification.warning({
          message: notificationMessage(t('proxies.actions.unableToObtainExitLocation'), [result.location.message]),
        })
      }
      else {
        ZNotification.warning({
          message: t('proxies.actions.unableToObtainExitLocation'),
        })
      }
    })
  }

  async function save() {
    if (saving.value || testingForm.value)
      return
    const name = form.name.trim()
    const proxyUrl = form.proxyUrl.trim()
    const maxWebsocketConnections = Number(form.maxWebsocketConnections)
    const location = form.customLocation
      ? normalizeRequestLocation(form.location)
      : null
    await saveAction.run(async () => {
      // 编辑时留空保留已保存的地址和认证，不能用脱敏地址覆盖原连接。
      await (editing.value
        ? updateProxy({
            id: editing.value.id,
            revision: editing.value.revision,
            name,
            autoLocation: false,
            maxWebsocketConnections,
            proxyUrl: proxyUrl || undefined,
            location,
          })
        : createProxy([
            {
              name,
              autoLocation: false,
              maxWebsocketConnections,
              proxyUrl,
              location,
            },
          ]).then(results => proxyResultData(results[0])))
      showForm.value = false
      ZNotification.success({
        message: t('proxies.actions.saved'),
      })
      await reloadAfterCreate()
    })
  }

  async function reloadAfterCreate() {
    resetSearch()
    await query.reloadFromStart()
  }

  async function setEnabled(proxy: OutboundProxyRecord, enabled: boolean) {
    if (updating.has(proxy.id) || testingIds.value.has(proxy.id))
      return
    updating.add(proxy.id)
    try {
      await updateProxy({
        id: proxy.id,
        revision: proxy.revision,
        name: proxy.name,
        enabled,
        ...(enabled
          ? {}
          : { disabledPolicy: disabledPolicy.value }),
      })
      showDisable.value = false
      ZNotification.success({
        message: enabled
          ? t('proxies.actions.proxyEnabled')
          : t('proxies.actions.disabled'),
      })
    }
    catch {}
    finally {
      updating.remove(proxy.id)
      await query.execute({ silent: true })
    }
  }

  function toggleEnabled(proxy: OutboundProxyRecord) {
    if (proxy.enabled) {
      pendingDisable.value = proxy
      disabledPolicy.value = proxy.disabledPolicy
      showDisable.value = true
    }
    else {
      void setEnabled(proxy, true)
    }
  }

  async function confirmDisable() {
    if (pendingDisable.value)
      await setEnabled(pendingDisable.value, false)
  }

  function setPage(page: number) {
    void query.execute({ page })
  }

  function setPageSize(size: number) {
    void query.execute({ page: 1, pageSize: size })
  }

  watch(() => form.proxyUrl, () => {
    formTestResult.value = null
  })

  function clearCredentials() {
    form.proxyUrl = ''
  }

  onMounted(() => void query.execute())

  return {
    search,
    proxies,
    loading,
    pagination,
    loadProxies: query.execute,
    reloadAfterCreate,
    showForm,
    editing,
    form,
    formTestResult,
    saving,
    testingIds,
    updatingIds,
    showDisable,
    pendingDisable,
    disabledPolicy,
    disabling,
    toggleEnabled,
    confirmDisable,
    testingConnection,
    detectingLocation,
    openForm,
    checkProxy,
    testSavedProxies,
    testConnection,
    detectLocation,
    save,
    setPage,
    setPageSize,
    clearCredentials,
  }
}
