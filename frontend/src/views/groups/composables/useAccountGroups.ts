import type { AccountGroup, AccountGroupPermissions, AccountModelAccess, FastMode } from '@/api'
import { normalizeRgbaHexColor } from '@codex-proxy/ui'
import { computed, onMounted, ref, shallowRef, watch } from 'vue'
import {
  createAccountGroup,
  deleteAccountGroup,
  disableAccountGroup,
  enableAccountGroup,
  getAccountGroups,
  updateAccountGroup,
} from '@/api'

import { useAsyncAction } from '@/composables/useAsyncAction'
import { useIdSet } from '@/composables/useIdSet'
import { usePagedQuery } from '@/composables/usePagedQuery'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'
import { DEFAULT_ACCOUNT_GROUP_COLOR } from '../constants'

export interface AccountGroupFormValue {
  fastMode: FastMode
  permissions: AccountGroupPermissions
  modelAccess: AccountModelAccess
  name: string
  description: string
  color: string
}

export function useAccountGroups(selectedRows: () => AccountGroup[]) {
  const searchQuery = shallowRef('')
  const showFormModal = shallowRef(false)
  const showDeleteModal = shallowRef(false)
  const showBatchDeleteModal = shallowRef(false)
  const showDisableModal = shallowRef(false)
  const selectedIds = ref<Set<string>>(new Set())
  const editingGroup = shallowRef<AccountGroup | null>(null)
  const pendingDeleteGroup = shallowRef<AccountGroup | null>(null)
  const pendingDisableGroup = shallowRef<AccountGroup | null>(null)
  const deleteImpact = shallowRef({ groups: 0, pluginMemberships: 0 })
  const form = ref<AccountGroupFormValue>(emptyForm())
  const savingAction = useAsyncAction()
  const deletingAction = useAsyncAction()
  const batchDeletingAction = useAsyncAction()
  const disablingAction = useAsyncAction()
  const updatingStatusGroups = useIdSet<string>()

  const query = usePagedQuery({
    tableId: 'account-groups',
    initialPageSize: 20,
    load: ({ page, pageSize }, options) =>
      getAccountGroups({
        page,
        pageSize,
        search: searchQuery.value.trim() || undefined,
      }, options),
  })

  const groups = query.items
  const pagination = computed(() => ({
    currentPage: query.page.value,
    pageSize: query.pageSize.value,
    total: query.total.value,
  }))
  const saving = savingAction.loading
  const deleting = deletingAction.loading
  const batchDeleting = batchDeletingAction.loading
  const disabling = disablingAction.loading
  const updatingStatusGroupIds = updatingStatusGroups.ids

  watch([showBatchDeleteModal, batchDeleting, groups], ([open, busy]) => {
    if (!open || busy)
      return
    // 一个账号可以加入多个分组，跨页勾选时按将解除的成员关系计数
    deleteImpact.value = {
      groups: selectedIds.value.size,
      pluginMemberships: selectedRows().reduce((sum, group) => sum + group.pluginMemberCount, 0),
    }
  }, { flush: 'post' })

  function openCreate() {
    editingGroup.value = null
    form.value = emptyForm()
    showFormModal.value = true
  }

  function openEdit(group: AccountGroup) {
    editingGroup.value = group
    form.value = {
      name: group.name,
      description: group.description ?? '',
      color: group.color,
      fastMode: group.fastMode,
      permissions: {
        allowImageGeneration: group.allowImageGeneration,
        allowSubagents: group.allowSubagents,
        allowSound: group.allowSound,
        allowVideoUnderstanding: group.allowVideoUnderstanding,
        allowLive: group.allowLive,
        allowTranscription: group.allowTranscription,
      },
      modelAccess: {
        ...group.modelAccess,
        models: [...group.modelAccess.models],
      },
    }
    showFormModal.value = true
  }

  async function save() {
    if (saving.value)
      return
    const name = form.value.name.trim()
    const color = normalizeRgbaHexColor(form.value.color)
    if (!color)
      return

    await savingAction.run(async () => {
      const updating = Boolean(editingGroup.value)
      const { permissions, ...fields } = form.value
      const changed: Partial<AccountGroupPermissions> = {}
      for (const key of Object.keys(permissions) as (keyof AccountGroupPermissions)[]) {
        if (permissions[key] !== editingGroup.value?.[key])
          changed[key] = permissions[key]
      }
      const payload = {
        ...fields,
        ...changed,
        name,
        color,
        description: form.value.description.trim() || null,
      }
      if (editingGroup.value)
        await updateAccountGroup({ ...payload, id: editingGroup.value.id })
      else
        await createAccountGroup(payload)
      showFormModal.value = false
      await query.execute()
      ZNotification.success({
        message: updating
          ? t('groups.actions.updated')
          : t('groups.actions.created'),
      })
    })
  }

  function requestToggle(group: AccountGroup) {
    if (group.enabled) {
      pendingDisableGroup.value = group
      showDisableModal.value = true
      return
    }
    void updatingStatusGroups.run(group.id, async () => {
      try {
        await enableAccountGroup({ id: group.id })
        await query.execute()
        ZNotification.success({
          message: t('groups.actions.enabled'),
        })
      }
      catch {}
    })
  }

  async function confirmDisable() {
    const group = pendingDisableGroup.value
    if (!group)
      return
    await disablingAction.run(async () => {
      await disableAccountGroup({ id: group.id })
      showDisableModal.value = false
      await query.execute()
      ZNotification.success({
        message: t('groups.actions.disabled'),
      })
    })
  }

  function requestDelete(group: AccountGroup) {
    pendingDeleteGroup.value = group
    showDeleteModal.value = true
  }

  async function confirmDelete() {
    const group = pendingDeleteGroup.value
    if (!group || deleting.value)
      return
    await deletingAction.run(async () => {
      await deleteAccountGroup({ id: group.id })
      const remaining = new Set(selectedIds.value)
      remaining.delete(group.id)
      selectedIds.value = remaining
      showDeleteModal.value = false
      await query.execute()
      ZNotification.success({
        message: t('groups.actions.groupDeleted'),
      })
    }, {
      onError: () => void query.execute(),
    })
  }

  async function confirmBatchDelete() {
    if (batchDeleting.value || selectedIds.value.size === 0)
      return

    let deletedCount = 0
    await batchDeletingAction.run(async () => {
      const failures: unknown[] = []
      for (const groupId of [...selectedIds.value]) {
        try {
          await deleteAccountGroup({ id: groupId }, { silent: true })
          deletedCount += 1
          const remaining = new Set(selectedIds.value)
          remaining.delete(groupId)
          selectedIds.value = remaining
        }
        catch (error: unknown) {
          failures.push(error)
        }
      }

      if (failures.length > 0)
        throw failures[0]

      await query.execute()
      showBatchDeleteModal.value = false
      ZNotification.success({
        message: t('groups.actions.deletedGroupDeletedGroups', { count: deletedCount }),
      })
    }, {
      errorText: false,
      onError: (error) => {
        void query.execute().catch(() => undefined)
        ZNotification.error({
          message: deletedCount > 0
            ? t('groups.actions.partialDeletion', {
                count: deletedCount,
                value: errorMessage(error, t('common.errors.operation')),
              })
            : errorMessage(error, t('groups.actions.batchDeletionFailed')),
        })
      },
    })
  }

  function handlePageChange(page: number) {
    void query.execute({ page })
  }

  function handlePageSizeChange(pageSize: number) {
    void query.execute({ page: 1, pageSize })
  }

  watch(searchQuery, (_value, _previous, onCleanup) => {
    const timer = setTimeout(() => {
      void query.reloadFromStart()
    }, 250)
    onCleanup(() => clearTimeout(timer))
  })
  onMounted(() => {
    void query.execute()
  })

  return {
    groups,
    loading: query.loading,
    pagination,
    searchQuery,
    showFormModal,
    showDeleteModal,
    showBatchDeleteModal,
    showDisableModal,
    selectedIds,
    editingGroup,
    pendingDeleteGroup,
    pendingDisableGroup,
    deleteImpact,
    form,
    saving,
    deleting,
    batchDeleting,
    disabling,
    updatingStatusGroupIds,
    openCreate,
    openEdit,
    save,
    requestToggle,
    confirmDisable,
    requestDelete,
    confirmDelete,
    confirmBatchDelete,
    handlePageChange,
    handlePageSizeChange,
  }
}

function emptyForm(): AccountGroupFormValue {
  return {
    name: '',
    description: '',
    color: DEFAULT_ACCOUNT_GROUP_COLOR,
    fastMode: 'default',
    permissions: {
      allowImageGeneration: true,
      allowSubagents: true,
      allowSound: true,
      allowVideoUnderstanding: true,
      allowLive: true,
      allowTranscription: true,
    },
    modelAccess: { mode: 'all', models: [] },
  }
}
