import type { Ref } from 'vue'
import type { FieldViolation } from '@/api/types/problem'
import { computed, shallowReactive, watch } from 'vue'
import { fieldMessage } from '@/api/request'

// 只接管当前表单有位置展示的字段。未映射的指针仍由请求层提示
export function useFieldErrors<T extends object, K extends keyof T & string>(
  form: Ref<T>,
  open: Ref<boolean>,
  fields: readonly K[],
) {
  const violations = shallowReactive(new Map<K, FieldViolation>())
  const fieldErrors = computed(() => {
    const messages: Partial<Record<K, string>> = {}
    for (const [key, problem] of violations)
      messages[key] = fieldMessage(problem)
    return messages
  })

  function onValidationError(errors: readonly FieldViolation[]) {
    if (!open.value)
      return false
    violations.clear()
    for (const error of errors) {
      const field = fields.find(key => error.pointer === `/${key}` || error.pointer.startsWith(`/${key}/`))
      if (field)
        violations.set(field, error)
    }
    return violations.size > 0
  }

  watch(open, () => violations.clear())
  // 单个输入也可能替换整个表单。先按字段值去重，再监听数组或对象内部的修改
  for (const key of fields) {
    const value = computed(() => form.value[key])
    watch(value, () => violations.delete(key), { deep: true })
  }

  return { fieldErrors, onValidationError }
}
