<script setup lang="ts">
import { ZEmpty, ZPageHeader, ZSegmented } from '@codex-proxy/ui'

import { Blocks } from '@lucide/vue'
import { storeToRefs } from 'pinia'
import { computed, onMounted } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute, useRouter } from 'vue-router'
import { pluginPageLocation } from '@/router/plugin'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'
import PluginFrame from '../components/plugin-frame/index.vue'
import PluginPageLoading from '../components/PluginPageLoading.vue'

const { t } = useI18n({ useScope: 'global' })

const route = useRoute()
const router = useRouter()
const directory = usePluginViewsStore()
const { pageViews, loading, loaded, loadError } = storeToRefs(directory)

const instanceId = computed(() => routeParam(route.params.instanceId))
const pageId = computed(() => routeParam(route.params.pageId))
const view = computed(() => pageViews.value.find(item => item.target.instanceId === instanceId.value) ?? null)
const page = computed(() => view.value?.pages.find(item => item.id === pageId.value) ?? null)
const pageOptions = computed(() => view.value?.pages.map(item => ({
  label: item.title,
  value: item.id,
})) ?? [])
const selectedPageId = computed({
  get: () => pageId.value,
  set: (nextPageId: string) => {
    const currentView = view.value
    const nextPage = currentView?.pages.find(item => item.id === nextPageId)
    if (currentView && nextPage)
      void router.push(pluginPageLocation(currentView, nextPage))
  },
})

function routeParam(value: string | string[] | undefined) {
  return Array.isArray(value)
    ? (value[0] ?? '')
    : (value ?? '')
}

onMounted(() => {
  void directory.ensureLoaded().catch(() => undefined)
})
</script>

<template>
  <div class="flex min-w-0 w-full flex-col gap-5">
    <ZPageHeader
      :title="page?.title ?? t('plugins.pluginPage')"
      :description="page?.description || (view ? t('plugins.page.configurationDescription', { name: view.name }) : t('plugins.page.description'))"
    />

    <PluginPageLoading v-if="loading && !loaded" />

    <ZEmpty
      v-else-if="!view || !page"
      class="min-h-0 flex-1 content-center"
      :icon="Blocks"
      :title="t('plugins.pluginPageIsUnavailable')"
      :description="loadError || t('plugins.page.unpublished')"
    />

    <section v-if="view && page" class="flex min-w-0 flex-col gap-4">
      <ZSegmented
        v-if="view.pages.length > 1"
        v-model="selectedPageId"
        class="w-max max-w-full shrink-0 overflow-x-auto"
        :options="pageOptions"
        :aria-label="t('plugins.pluginPage')"
        size="small"
      />
      <PluginFrame :view="view" :page="page" @ready="route.meta.revealPluginPage?.()" />
    </section>
  </div>
</template>
