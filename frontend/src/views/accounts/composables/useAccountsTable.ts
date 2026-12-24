import type { Ref } from 'vue'
import type { Account } from '@/api'

import { shallowReactive, watch } from 'vue'
import { useTableSelection } from '@/composables/useTableSelection'
import { t } from '@/i18n'

export function useAccountsTable(accounts: Ref<Account[]>) {
  // 保持数组引用稳定，展开时只让读取展开状态的按钮和详情响应变化。
  const expandedRowKeys = shallowReactive<string[]>([])
  const selection = useTableSelection()
  const { selectedIds } = selection
  // 翻页后保留已选账号，批量编辑、导出和删除使用同一份记录
  const selectedAccountsById = shallowReactive(new Map<string, Account>())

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
    const index = expandedRowKeys.indexOf(accountId)
    if (index === -1)
      expandedRowKeys.push(accountId)
    else
      expandedRowKeys.splice(index, 1)
  }

  return {
    ...selection,
    selectedAccountsById,
    getSelectedAccounts,
    expandedRowKeys,
    toggleExpanded,
  }
}
