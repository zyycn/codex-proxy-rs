import type { AccountGroup, AccountGroupPermissions, AccountModelAccess, FastMode } from '@/api'
import { normalizeRgbaHexColor } from '@codex-proxy/ui'
import { computed, onMounted, ref, shallowRef, watch } from 'vue'
import {
  createAccountGroup,
  deleteAccountGroups,
  disableAccountGroup,
  enableAccountGroup,
  getAccountGroups,
  MAX_ACCOUNT_GROUP_BATCH_SIZE,
  updateAccountGroup,
} from '@/api'

import { useAsyncAction } from '@/composables/useAsyncAction'
import { useDeleteConfirmation } from '@/composables/useDeleteConfirmation'
import { useIdSet } from '@/composables/useIdSet'
import { usePagedQuery } from '@/composables/usePagedQuery'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { DEFAULT_ACCOUNT_GROUP_COLOR } from '../constants'

export interface AccountGroupFormValue {
  fastMode: FastMode
  permissions: AccountGroupPermissions
  modelAccess: AccountModelAccess
  name: string
  description: string
  color: string
}

export function useAccountGroups() {
  const searchQuery = shallowRef('')
  const showFormModal = shallowRef(false)
  const showDisableModal = shallowRef(false)
  const selectedIds = ref<Set<string>>(new Set())
  const editingGroup = shallowRef<AccountGroup | null>(null)
  const pendingDisableGroup = shallowRef<AccountGroup | null>(null)
  const form = ref<AccountGroupFormValue>(emptyForm())
  const savingAction = useAsyncAction()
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
  const disabling = disablingAction.loading
  const updatingStatusGroupIds = updatingStatusGroups.ids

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

  const deletion = useDeleteConfirmation<AccountGroup>({
    selectedIds,
    limit: MAX_ACCOUNT_GROUP_BATCH_SIZE,
    submit: ids => deleteAccountGroups(ids, { silent: true }),
    reload: () => query.execute(),
    success: (count, single) => single
      ? t('groups.actions.groupDeleted')
      : t('groups.actions.deletedGroupDeletedGroups', { count }),
    partial: (count, value) => t('groups.actions.partialDeletion', { count, value }),
  })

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
    ...deletion,
    showDisableModal,
    selectedIds,
    editingGroup,
    pendingDisableGroup,
    form,
    saving,
    disabling,
    updatingStatusGroupIds,
    openCreate,
    openEdit,
    save,
    requestToggle,
    confirmDisable,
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
