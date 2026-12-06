<script setup lang="ts">
import type { SidebarItem } from '@codex-proxy/ui'
import type { RouteLocationRaw } from 'vue-router'
import type { PluginManagementView } from '@/api'
import { ZIconButton, ZMotionIcon, ZSidebar } from '@codex-proxy/ui'
import {
  ArrowUpCircle,
  Blocks,
  BringToFront,
  ChartNoAxesColumn,
  FolderTree,
  KeyRound,
  LayoutDashboard,
  LogOut,
  Moon,
  Network,
  Palette,
  PanelLeftClose,
  PanelLeftOpen,
  Puzzle,
  Settings,
  Sun,
  Users,
} from '@lucide/vue'
import { storeToRefs } from 'pinia'
import { computed, onMounted, useTemplateRef } from 'vue'
import { useI18n } from 'vue-i18n'
import { isNavigationFailure, NavigationFailureType, useRoute, useRouter } from 'vue-router'
import AppBrandMark from '@/components/AppBrandMark.vue'
import AppLanguageMenu from '@/components/AppLanguageMenu.vue'
import { systemUpdateChannelLabels } from '@/layout/constants/system-update-channels'
import { pendingRoute, prefetchRoute } from '@/router'
import { pluginPageLocation, shortPluginInstanceId } from '@/router/plugin'
import { useAuthStore } from '@/stores/modules/auth'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'
import { normalizeSystemVersion, useSystemUpdateStore } from '@/stores/modules/system-update'
import { useThemeStore } from '@/stores/modules/theme'

const props = withDefaults(defineProps<{
  collapse?: boolean
  mobile?: boolean
}>(), {
  collapse: false,
  mobile: false,
})
const emit = defineEmits<{
  close: []
  navigate: []
  openSystemUpdate: []
  toggle: []
}>()

const { t } = useI18n({ useScope: 'global' })
const sidebar = useTemplateRef<InstanceType<typeof ZSidebar>>('sidebar')
const route = useRoute()
const router = useRouter()
const authStore = useAuthStore()
const pluginViewsStore = usePluginViewsStore()
const systemUpdateStore = useSystemUpdateStore()
const themeStore = useThemeStore()
const { pageViews: pluginPageViews } = storeToRefs(pluginViewsStore)
const { version, hasUpdate } = storeToRefs(systemUpdateStore)
const { effectiveTheme } = storeToRefs(themeStore)
const { toggleTheme } = themeStore
const isCollapsed = computed(() => !props.mobile && props.collapse)

const pluginViewNameCounts = computed(() => pluginPageViews.value.reduce((counts, view) => {
  const title = view.pages[0]?.title ?? view.name
  counts.set(title, (counts.get(title) ?? 0) + 1)
  return counts
}, new Map<string, number>()))

const navItems = computed<SidebarItem[]>(() => [
  {
    index: '/',
    label: t('navigation.overview'),
    icon: LayoutDashboard,
  },
  {
    index: '/accounts',
    label: t('navigation.accounts'),
    icon: Users,
  },
  {
    index: '/proxies',
    label: t('navigation.proxies'),
    icon: Network,
  },
  {
    index: '/groups',
    label: t('navigation.groups'),
    icon: FolderTree,
  },
  {
    index: '/keys',
    label: t('navigation.apiKeys'),
    icon: KeyRound,
  },
  {
    index: '/usage',
    label: t('navigation.usage'),
    icon: ChartNoAxesColumn,
  },
  {
    index: 'plugins',
    label: t('navigation.plugins'),
    icon: Puzzle,
    children: [
      {
        index: '/plugins',
        label: t('navigation.pluginManagement'),
        icon: BringToFront,
      },
      ...pluginPageViews.value.map(view => ({
        index: `plugin:${view.target.instanceId}`,
        label: pluginViewLabel(view),
        icon: Blocks,
      })),
    ],
  },
  {
    index: '/theme',
    label: t('navigation.appearance'),
    icon: Palette,
  },
  {
    index: '/settings',
    label: t('navigation.settings'),
    icon: Settings,
  },
])
const activeIndex = computed(() => {
  const current = pendingRoute.value ?? route
  if (current.path.startsWith('/plugins')) {
    if (current.name === 'plugins')
      return '/plugins'
    const view = pluginPageViews.value.find(item => current.name === 'plugin-page' && current.params.instanceId === item.target.instanceId)
    return view
      ? `plugin:${view.target.instanceId}`
      : 'plugins'
  }
  return navItems.value.find(item => item.index !== '/' && current.path.startsWith(item.index))?.index ?? '/'
})

function resolveNavTarget(index: string): RouteLocationRaw | null {
  if (index === 'plugins')
    return '/plugins'
  if (index.startsWith('plugin:')) {
    const view = pluginPageViews.value.find(item => `plugin:${item.target.instanceId}` === index)
    const page = view?.pages[0]
    if (!view || !page)
      return null
    return pluginPageLocation(view, page)
  }
  return index
}

const navTargetByLabel = computed(() => {
  const targets = new Map<string, RouteLocationRaw>()
  const collect = (items: SidebarItem[]) => {
    for (const item of items) {
      const target = resolveNavTarget(item.index)
      if (target)
        targets.set(item.label, target)
      if (item.children?.length)
        collect(item.children)
    }
  }
  collect(navItems.value)
  return targets
})

function handleSidebarPrefetch(event: Event) {
  const button = (event.target as Element | null)?.closest('nav button')
  if (!button)
    return
  const label = button.getAttribute('aria-label') || button.textContent?.trim()
  if (!label)
    return
  const target = navTargetByLabel.value.get(label)
  if (target)
    prefetchRoute(target)
}

function pluginViewLabel(view: PluginManagementView) {
  const title = view.pages[0]?.title ?? view.name
  if (pluginViewNameCounts.value.get(title) === 1)
    return title
  const duplicateName = pluginPageViews.value.some(item => item !== view && item.name === view.name && item.pages[0]?.title === title)
  return `${title} · ${duplicateName
    ? shortPluginInstanceId(view.target.instanceId)
    : view.name}`
}

async function handleSelect(index: string) {
  const target = resolveNavTarget(index)
  if (!target) {
    sidebar.value?.updateActiveIndex(activeIndex.value)
    return
  }
  // 移动端点击后先收起抽屉，避免慢网跳转期间遮挡主区域
  if (props.mobile)
    emit('navigate')
  try {
    const failure = await router.push(target)
    if (!failure || isNavigationFailure(failure, NavigationFailureType.duplicated)) {
      if (!props.mobile)
        emit('navigate')
      return
    }
    // 守卫拒绝时恢复高亮到当前页，被更新的跳转取代时保留新目标高亮
    if (!isNavigationFailure(failure, NavigationFailureType.cancelled))
      sidebar.value?.updateActiveIndex(activeIndex.value)
  }
  catch {
    sidebar.value?.updateActiveIndex(activeIndex.value)
  }
}

function openSystemUpdate() {
  emit('openSystemUpdate')
}

async function handleLogout() {
  if (!await authStore.logout())
    return
  await router.push('/login')
  emit('navigate')
}

const themeToggleLabel = computed(() => effectiveTheme.value === 'dark'
  ? t('appearance.switchToLight')
  : t('appearance.switchToDark'))
const runningVersion = computed(() => {
  const current = version.value
  const number = normalizeSystemVersion(current?.version)
  if (!current || !number)
    return null

  const channel = current.updateChannel
  const full = `v${number}`
  return {
    full,
    short: channel === 'unknown'
      ? full
      : full.split(/[-+]/, 1)[0],
    channelLabel: channel === 'stable' || channel === 'unknown'
      ? ''
      : systemUpdateChannelLabels[channel],
  }
})
const updateButtonLabel = computed(() => hasUpdate.value
  ? t('navigation.update.available')
  : t('navigation.update.open'))

onMounted(() => {
  void pluginViewsStore.ensureLoaded().catch(() => undefined)
})
</script>

<template>
  <ZSidebar
    ref="sidebar"
    class="z-20"
    :class="mobile ? 'flex' : 'hidden min-[961px]:flex'"
    :items="navItems"
    :default-active="activeIndex"
    :collapse="isCollapsed"
    :navigation-label="t('navigation.mainLabel')"
    @select="handleSelect"
    @pointerover="handleSidebarPrefetch"
    @focusin="handleSidebarPrefetch"
  >
    <template #brand-icon>
      <ZMotionIcon
        variant="brand"
        class="inline-flex size-11 items-center justify-center relative -top-0.5 rounded-z"
      >
        <AppBrandMark class="block size-11 select-none" />
      </ZMotionIcon>
    </template>
    <template #brand>
      <div class="flex items-center gap-1.5">
        <strong class="text-base leading-[1.1] font-heavy text-z-text">Codex Proxy</strong>
        <span
          v-if="runningVersion?.channelLabel"
          class="shrink-0 rounded bg-z-warning-container-active px-1.25 text-[10px] leading-[15px] font-semibold text-z-warning-on-container"
        >
          {{ runningVersion.channelLabel }}
        </span>
      </div>
      <span class="mt-1.5 flex h-4.5 min-w-0 items-center gap-2">
        <span class="shrink-0 text-xs leading-none font-emphasis text-z-text-secondary"> Rust build </span>
        <button
          v-if="runningVersion"
          type="button"
          class="inline-flex h-4.5 min-w-0 cursor-pointer items-center gap-1 rounded-z-sm border-0 px-1.5 font-mono text-[10px] leading-none font-bold transition-colors outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline focus-visible:ring-offset-2 focus-visible:ring-offset-z-bg-container"
          :class="[
            hasUpdate
              ? 'bg-z-success-container text-z-success-on-container hover:bg-z-success-container-hover'
              : 'bg-z-fill-quaternary text-z-text-quaternary hover:bg-z-fill-tertiary hover:text-z-text-secondary',
          ]"
          :aria-label="updateButtonLabel"
          :aria-description="runningVersion.full"
          @click="openSystemUpdate"
        >
          <span class="truncate">{{ runningVersion.short }}</span>
          <ArrowUpCircle v-if="hasUpdate" class="size-3 shrink-0 text-z-success" />
        </button>
      </span>
    </template>
    <template #footer>
      <div
        class="bg-z-fill-quaternary"
        :class="isCollapsed ? 'grid gap-1 rounded-z p-1' : 'grid min-h-11 grid-cols-[4.25rem_auto] items-center justify-between rounded-z-lg px-2'"
      >
        <span
          v-if="!isCollapsed"
          class="inline-flex h-7 items-center justify-self-start gap-1.5 whitespace-nowrap rounded-lg bg-z-success-container px-2 text-xs leading-none font-emphasis text-z-success-on-container"
        >
          <i class="size-1.5 rounded-full bg-z-success" />
          {{ t('navigation.online') }}
        </span>

        <div :class="isCollapsed ? 'grid justify-items-center gap-1' : 'flex shrink-0 items-center gap-1 [&_button]:max-w-8'">
          <ZIconButton
            v-if="isCollapsed && hasUpdate"
            type="success" variant="plain"
            size="default"
            :aria-label="updateButtonLabel"
            @click="openSystemUpdate"
          >
            <ArrowUpCircle :size="19" />
          </ZIconButton>

          <ZIconButton
            :size="isCollapsed ? 'default' : 'small'"
            :aria-label="t('auth.signOut')"
            type="danger"
            :disabled="authStore.loading || !authStore.isAuthenticated"
            @click="handleLogout"
          >
            <LogOut :size="isCollapsed ? 19 : 18" />
          </ZIconButton>

          <ZIconButton
            :size="isCollapsed ? 'default' : 'small'"
            :aria-label="themeToggleLabel"
            @click="toggleTheme($event)"
          >
            <Sun v-if="effectiveTheme === 'dark'" :size="isCollapsed ? 19 : 18" />
            <Moon v-else :size="isCollapsed ? 19 : 18" />
          </ZIconButton>

          <AppLanguageMenu :size="isCollapsed ? 'default' : 'small'" />

          <ZIconButton v-if="mobile" size="small" :aria-label="t('navigation.sidebar.close')" @click="emit('close')">
            <PanelLeftClose :size="18" />
          </ZIconButton>

          <ZIconButton
            v-else
            :size="isCollapsed ? 'default' : 'small'"
            data-sidebar-toggle
            :aria-label="isCollapsed ? t('navigation.sidebar.expand') : t('navigation.sidebar.collapse')"
            @click="emit('toggle')"
          >
            <PanelLeftOpen v-if="isCollapsed" :size="19" />
            <PanelLeftClose v-else :size="18" />
          </ZIconButton>
        </div>
      </div>
    </template>
  </ZSidebar>
</template>
