import type { Ref } from 'vue'
import type { PluginArtifactMetadata, PluginCapabilityBinding } from '@/api'
import { computed, ref } from 'vue'
import { pluginRequestBindingEntries } from '../utils/model'

export function usePluginBindingDrafts(bindings: Ref<PluginCapabilityBinding[]>, metadata: () => PluginArtifactMetadata) {
  function keyOf(binding: Pick<PluginCapabilityBinding, 'contribution' | 'stage' | 'event'>) {
    return `${binding.contribution}:${binding.stage}:${binding.event ?? ''}`
  }

  function hasScope(binding: PluginCapabilityBinding) {
    return Boolean(binding.clientKeyIds.length || binding.accountGroupIds.length || binding.models.length || binding.providerIds.length)
  }

  const globalScopes = ref(new Set(bindings.value.filter(binding => !hasScope(binding)).map(keyOf)))
  type RequestScope = Pick<PluginCapabilityBinding, 'clientKeyIds' | 'accountGroupIds' | 'models' | 'providerIds'>
  const scopeDrafts = new Map<string, RequestScope>()

  const entries = computed(() => pluginRequestBindingEntries(metadata()).map((entry) => {
    const key = keyOf(entry)
    const binding = bindings.value.find(item => keyOf(item) === key)
    const custom = entry.scope !== 'none' && !globalScopes.value.has(key)
    return {
      ...entry,
      key,
      binding,
      custom,
      invalid: binding && custom && !hasScope(binding),
    }
  }))

  function patch(key: string, value: Partial<PluginCapabilityBinding>) {
    bindings.value = bindings.value.map(binding => keyOf(binding) === key
      ? {
          ...binding,
          ...value,
        }
      : binding)
  }

  // 仅在本次编辑中暂存，关闭的绑定不进入保存请求。
  const paused = new Map<string, PluginCapabilityBinding>()
  const order = bindings.value.map(keyOf)
  // 同一插件的所有观察事件共用一个执行顺序。
  const observationOrder = bindings.value.find(item => item.stage === 'observation')?.order ?? 0

  function toggle(entry: typeof entries.value[number], enabled: boolean) {
    const { key, stage } = entry
    const current = entry.binding
    if (!enabled && current) {
      paused.set(key, current)
      bindings.value = bindings.value.filter(binding => binding !== current)
      return
    }
    if (!enabled || current)
      return

    const draft = paused.get(key)
    if (draft) {
      paused.delete(key)
      // 按初始顺序恢复，避免先后关闭多项时因下标变化而错位。
      const before = new Set(order.slice(0, order.indexOf(key)))
      const index = bindings.value.filter(item => before.has(keyOf(item))).length
      const restored = [...bindings.value]
      restored.splice(index, 0, draft)
      bindings.value = restored
      return
    }

    order.push(key)
    globalScopes.value.add(key)
    bindings.value = [
      ...bindings.value,
      {
        contribution: entry.contribution,
        stage,
        event: entry.event,
        order: stage === 'observation'
          ? observationOrder
          : 0,
        failurePolicy: stage === 'observation'
          ? 'observe'
          : stage === 'retry'
            ? 'delegate'
            : 'reject',
        providerIds: [],
        models: [],
        clientKeyIds: [],
        accountGroupIds: [],
        identityBindings: [],
      },
    ]
  }

  function setGlobal(entry: typeof entries.value[number], value: boolean) {
    const { key, binding } = entry
    if (!binding)
      return
    if (value) {
      if (entry.custom) {
        const { clientKeyIds, accountGroupIds, models, providerIds } = binding
        scopeDrafts.set(key, {
          clientKeyIds,
          accountGroupIds,
          models,
          providerIds,
        })
      }
      globalScopes.value.add(key)
      patch(key, {
        clientKeyIds: [],
        accountGroupIds: [],
        models: [],
        providerIds: [],
      })
    }
    else {
      globalScopes.value.delete(key)
      const draft = scopeDrafts.get(key)
      if (draft)
        patch(key, draft)
    }
  }

  return {
    entries,
    patch,
    toggle,
    setGlobal,
  }
}
