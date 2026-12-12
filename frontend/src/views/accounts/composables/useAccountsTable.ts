import type { Ref } from 'vue'
import type { Account } from '@/api'

import { computed, ref, shallowReactive, watch } from 'vue'
import { usePageSelection } from '@/composables/usePageSelection'
import { t } from '@/i18n'

export function useAccountsTable(accounts: Ref<Account[]>) {
  const expandedAccountIds = ref<Set<string>>(new Set())
  const selection = usePageSelection(accounts)
  const { selectedIds } = selection
  // 翻页后保留已选账号，批量编辑、导出和删除使用同一份记录
  const selectedAccountsById = shallowReactive(new Map<string, Account>())
  const expandedRowKeys = computed(() => [...expandedAccountIds.value])

  watch(
    [accounts, selectedIds],
    ([rows, ids]) => {
      for (const account of rows) {
        if (ids.has(account.id))
          selectedAccountsById.set(account.id, account)
      }
      for (const accountId of selectedAccountsById.keys()) {
        if (!ids.has(accountId))
          selectedAccountsById.delete(accountId)
      }
    },
    { immediate: true, flush: 'sync' },
  )

  function getSelectedAccounts() {
    return [...selectedIds.value].map((id) => {
      const account = selectedAccountsById.get(id)
      if (!account)
        throw new Error(t('accounts.actions.staleAccount', { id }))
      return account
    })
  }

  function toggleExpanded(accountId: string) {
    const next = new Set(expandedAccountIds.value)
    if (next.has(accountId)) {
      next.delete(accountId)
    }
    else {
      next.add(accountId)
    }
    expandedAccountIds.value = next
  }

  return {
    ...selection,
    selectedAccountsById,
    getSelectedAccounts,
    expandedAccountIds,
    expandedRowKeys,
    toggleExpanded,
  }
}
