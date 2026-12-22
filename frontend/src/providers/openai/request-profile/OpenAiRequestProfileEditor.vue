<script setup lang="ts">
import type { ProfileOptions, ProfilePreview, ProfileSelection } from './profile'
import type { ProfileChoice } from '@/api'
import type { ProfileEditorProps } from '@/components/request-profile/useProfileEditor'
import { ZSkeleton } from '@codex-proxy/ui'
import ProfileEditorFrame from '@/components/request-profile/ProfileEditorFrame.vue'
import { useProfileEditor } from '@/components/request-profile/useProfileEditor'
import { needsProfileInput } from './profile'
import ProfileFields from './ProfileFields.vue'

const props = defineProps<ProfileEditorProps<ProfileSelection>>()
const model = defineModel<ProfileChoice<ProfileSelection> | null | undefined>({ required: true })
const { options, preview, fieldSelection, fieldsDisabled, source, frame, loading, previewing } = useProfileEditor<ProfileSelection, ProfileOptions, ProfilePreview>(
  'openai',
  model,
  props,
  {
    defaultSelection: options => options.presets[0]?.configuration,
    needsInput: needsProfileInput,
    showPreview: selection => selection.mode !== 'custom' && selection.versionMode !== 'fixed',
  },
)
</script>

<template>
  <ProfileEditorFrame v-model="source" v-bind="frame" :side-by-side="!allowInherit">
    <template #source-extra>
      <slot name="source-extra" />
    </template>
    <ProfileFields
      v-if="options"
      :model-value="fieldSelection ?? null"
      :options="options"
      :preview="preview"
      :previewing="previewing"
      :disabled="fieldsDisabled"
      :aria-busy="loading || undefined"
      @update:model-value="model = $event"
    />
    <div v-else-if="loading && !allowInherit" class="grid gap-4" aria-hidden="true">
      <div v-for="row in 2" :key="row" class="grid gap-4 sm:grid-cols-2">
        <div v-for="field in 2" :key="field" class="grid gap-2">
          <ZSkeleton class="h-4 w-20" />
          <ZSkeleton class="h-z-control" />
        </div>
      </div>
    </div>
  </ProfileEditorFrame>
</template>
