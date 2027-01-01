import type { Ref } from 'vue'
import type { PassthroughConfiguration, PassthroughProfilePreview, ProfileChoice, RequestProfileOptions, RequestProfilePreview } from '@/api'
import { isEqual } from 'es-toolkit'
import { computed, shallowRef, watch } from 'vue'
import { getRequestProfileOptions, previewRequestProfile } from '@/api'
import { useRequestState } from '@/composables/useRequestState'
import { notification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'

export interface ProfileEditorProps<Selection> {
  active: boolean
  disabled: boolean
  allowInherit: boolean
  allowPreserve: boolean
  draft?: Selection
  saveDraft: (selection: Selection) => void
}

export function useProfileEditor<
  Selection extends object,
  Options extends RequestProfileOptions<Selection>,
  Preview extends RequestProfilePreview,
>(
  provider: string,
  model: Ref<ProfileChoice<Selection> | null | undefined>,
  props: ProfileEditorProps<Selection>,
  editor: {
    defaultSelection: (options: Options) => Selection | undefined
    needsInput: (configuration: Selection, options: Options) => boolean
    showPreview?: (configuration: Selection) => boolean
    retainedFields?: (configuration: ProfileChoice<Selection>) => object
  },
) {
  const options = shallowRef<Options>()
  const optionsRequest = useRequestState()
  const previewRequest = useRequestState(error => notification.error({
    message: errorMessage(error),
    deduplicate: true,
  }))
  function passthroughChoice(value: ProfileChoice<Selection>) {
    const configuration = options.value?.passthroughConfiguration
    if (!configuration)
      return undefined
    return {
      ...configuration,
      ...editor.retainedFields?.(value),
    }
  }

  function isPassthrough(value: ProfileChoice<Selection> | undefined): value is PassthroughConfiguration {
    return !!value && isEqual(value, passthroughChoice(value))
  }

  const choice = computed(() => model.value ?? options.value?.globalConfiguration)
  const effective = computed(() => isPassthrough(choice.value)
    ? undefined
    : choice.value)
  // 透传时只在表单中保留草稿或默认值，预览和校验仍使用实际选择。
  const fieldSelection = computed(() => effective.value ?? props.draft ?? (options.value && editor.defaultSelection(options.value)))
  const previewInput = computed(() => options.value && effective.value && model.value !== undefined
    ? { configuration: model.value, globalConfiguration: options.value.globalConfiguration }
    : undefined)
  const previewResult = shallowRef<{ input: NonNullable<typeof previewInput.value>, data: Preview | PassthroughProfilePreview }>()
  const currentPreview = computed(() => {
    const result = previewResult.value
    if (!result || !isEqual(result.input, previewInput.value))
      return undefined
    return result.data
  })
  const preview = computed(() => currentPreview.value?.versionSource === 'passthrough'
    ? undefined
    : currentPreview.value)
  const incomplete = computed(() => !!effective.value && !!options.value && editor.needsInput(effective.value, options.value))
  const inherited = computed(() => props.allowInherit && model.value === null)
  const source = computed({
    get: () => model.value === undefined
      ? 'keep'
      : inherited.value
        ? 'global'
        : isPassthrough(choice.value)
          ? 'passthrough'
          : 'independent',
    set: (value: string) => {
      if (effective.value && (model.value || !props.allowInherit))
        props.saveDraft(effective.value)
      if (value === 'keep') {
        model.value = undefined
      }
      else if (value === 'global') {
        model.value = null
      }
      else if (choice.value && options.value) {
        if (value === 'passthrough') {
          const selection = passthroughChoice(choice.value)
          if (selection)
            model.value = selection
          return
        }
        const selection = props.draft ?? fieldSelection.value
        if (selection) {
          model.value = {
            ...selection,
            ...editor.retainedFields?.(props.draft ?? choice.value),
          }
        }
      }
    },
  })
  const frame = computed(() => ({
    allowInherit: props.allowInherit,
    allowPreserve: props.allowPreserve,
    allowPassthrough: !!options.value?.passthroughConfiguration,
    sourceDisabled: props.disabled || optionsRequest.loading.value || !options.value,
    loadError: optionsRequest.error.value,
    showFields: source.value === 'independent' || source.value === 'passthrough',
    showPreview: model.value !== undefined && (inherited.value || !effective.value || !editor.showPreview || editor.showPreview(effective.value)),
    passthrough: isPassthrough(choice.value) || currentPreview.value?.versionSource === 'passthrough',
    preview: preview.value,
    previewing: optionsRequest.loading.value || previewRequest.loading.value,
    needsInput: incomplete.value,
  }))
  const fieldsDisabled = computed(() => frame.value.sourceDisabled || source.value !== 'independent')

  watch(() => props.active, async (active, _, onCleanup) => {
    if (!active)
      return
    previewResult.value = undefined
    if (props.allowInherit)
      options.value = undefined
    const requestId = optionsRequest.start()
    onCleanup(() => optionsRequest.invalidate())
    try {
      const result = await getRequestProfileOptions<Options>(provider, { signal: optionsRequest.signal, silent: true })
      if (optionsRequest.isCurrent(requestId))
        options.value = result
    }
    catch (error) {
      optionsRequest.fail(requestId, error)
    }
    finally {
      optionsRequest.finish(requestId)
    }
  }, { immediate: true })

  const readyToPreview = computed(() => props.active && !optionsRequest.loading.value && !optionsRequest.error.value && !incomplete.value)
  watch([readyToPreview, previewInput], ([ready, input], _, onCleanup) => {
    if (!ready || !input || currentPreview.value)
      return
    const requestId = previewRequest.start()
    const timer = setTimeout(async () => {
      try {
        const result = await previewRequestProfile<Preview | PassthroughProfilePreview>(
          provider,
          { configuration: input.configuration },
          { signal: previewRequest.signal, silent: true },
        )
        if (previewRequest.isCurrent(requestId))
          previewResult.value = { input, data: result }
      }
      catch (error) {
        previewRequest.fail(requestId, error)
      }
      finally {
        previewRequest.finish(requestId)
      }
    }, 250)
    onCleanup(() => {
      clearTimeout(timer)
      previewRequest.invalidate()
    })
  }, { immediate: true })

  return {
    options,
    preview,
    fieldSelection,
    fieldsDisabled,
    frame,
    source,
    loading: optionsRequest.loading,
    previewing: previewRequest.loading,
  }
}
