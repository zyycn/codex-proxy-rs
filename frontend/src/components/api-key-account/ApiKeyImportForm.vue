<script setup lang="ts">
import { ZForm } from '@codex-proxy/ui'
import { onActivated, ref, useTemplateRef } from 'vue'
import ApiKeyFields from './ApiKeyFields.vue'

const props = defineProps<{ disabled: boolean, baseUrlPlaceholder: string }>()
const emit = defineEmits<{
  create: [document: { authentication_kind: 'api_key', base_url: string, api_key: string }]
}>()
const connection = ref({ base_url: '', apiKey: '' })
const form = useTemplateRef<InstanceType<typeof ZForm>>('form')

onActivated(() => form.value?.clearValidate())

async function submit() {
  if (!props.disabled && await form.value?.validate().catch(() => false)) {
    emit('create', {
      authentication_kind: 'api_key',
      base_url: connection.value.base_url.trim(),
      api_key: connection.value.apiKey,
    })
  }
}
</script>

<template>
  <ZForm ref="form" :model="{ connection }" scroll-to-error focus-on-error novalidate @submit="submit">
    <ApiKeyFields v-model:base-url="connection.base_url" v-model:api-key="connection.apiKey" :base-url-placeholder="baseUrlPlaceholder" :disabled="disabled" />
  </ZForm>
</template>
