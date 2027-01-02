import type { FormInstance, FormRule } from '@codex-proxy/ui'
import type { Ref } from 'vue'
import type { FieldViolation } from '@/api/request'
import { cloneDeep, isEqual } from 'es-toolkit'
import { get } from 'es-toolkit/compat'
import { computed, nextTick, shallowRef } from 'vue'
import { fieldMessage } from '@/api/request'
import { settingLabel, settingPath } from '../utils/settingFields'

export function useSettingsValidation(model: Readonly<Ref<object>>, form: Readonly<Ref<FormInstance | null>>) {
  const rejected = shallowRef<{ path: string, error: FieldViolation, value: unknown }[]>([])
  const issues = computed(() => rejected.value
    .filter(item => isEqual(get(model.value, item.path), item.value))
    .map(item => ({
      path: item.path,
      label: settingLabel(item.path),
      message: fieldMessage(item.error),
      linked: !!form.value?.getField(item.path),
    })))
  const serverRules = shallowRef<Record<string, FormRule>>({})

  function onValidationError(errors: readonly FieldViolation[]) {
    rejected.value = errors.map((error) => {
      const path = settingPath(error.pointer)
      return {
        error,
        path,
        value: cloneDeep(get(model.value, path)),
      }
    })
  }

  // 通过表单自己的校验状态定位并显示服务端错误，避免下一次输入或提交继续执行旧规则。
  async function markFields() {
    await nextTick()
    const linked = issues.value.filter(item => item.linked)
    if (!linked.length)
      return
    serverRules.value = Object.fromEntries(linked.map(({ path, message }) => [
      path,
      {
        validator: () => false,
        message,
      },
    ]))
    try {
      await nextTick()
      await form.value?.validateField(Object.keys(serverRules.value), () => {})
    }
    finally {
      serverRules.value = {}
    }
    return linked[0]?.path
  }

  function clearIssues() {
    rejected.value = []
  }

  return {
    issues,
    onValidationError,
    markFields,
    clearIssues,
    serverRules,
  }
}
