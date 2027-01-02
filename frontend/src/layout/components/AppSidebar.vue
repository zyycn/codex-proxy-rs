<script setup lang="ts">
import type { Component } from 'vue'
import type { RouteLocationRaw } from 'vue-router'
import type { PluginManagementView } from '@/api'
import { ZAside, ZIconButton, ZMenu, ZMenuItem, ZMotionIcon, ZPopover, ZScrollbar, ZSubMenu } from '@codex-proxy/ui'
import {
  ArrowUpCircle,
  Blocks,
  Boxes,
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
import AppLanguageMenu from '@/components/AppLanguageMenu.vue'
import FestivalBrand from '@/components/festival/FestivalBrand.vue'
import IconHintPopover from '@/components/IconHintPopover.vue'
import { usePluginPreload } from '@/composables/usePluginPreload'
import { normalizeSystemVersion, useSystemUpdate } from '@/layout/composables/useSystemUpdate'
import { systemUpdateChannelLabels } from '@/layout/constants/system-update-channels'
import { pluginPageLocation, preloadPluginPage, shortPluginInstanceId } from '@/router/plugin'
import { useAuthStore } from '@/stores/modules/auth'
import { usePluginViewsStore } from '@/stores/modules/plugin-views'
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
const sidebar = useTemplateRef<InstanceType<typeof ZMenu>>('sidebar')
const route = useRoute()
const router = useRouter()
const authStore = useAuthStore()
const pluginViewsStore = usePluginViewsStore()
const preload = usePluginPreload()
const themeStore = useThemeStore()
const { pageViews: pluginPageViews } = storeToRefs(pluginViewsStore)
const { version, hasUpdate, clustered } = useSystemUpdate()
const { effectiveTheme } = storeToRefs(themeStore)
const { toggleTheme } = themeStore
const isCollapsed = computed(() => !props.mobile && props.collapse)

const pluginViewNameCounts = computed(() => pluginPageViews.value.reduce((counts, view) => {
  const title = view.pages[0]?.title ?? view.name
  counts.set(title, (counts.get(title) ?? 0) + 1)
  return counts
}, new Map<string, number>()))

const menuShowTimeout = 800
const menuHideTimeout = 200

interface NavigationItem {
  index: string
  label: string
  icon: Component
  children?: NavigationItem[]
  view?: PluginManagementView
}

const navItems = computed<NavigationItem[]>(() => [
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
        view,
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
const menuItems = computed(() => navItems.value.map(item => ({
  ...item,
  shortcut: isCollapsed.value && item.children?.length === 1
    ? item.children[0]
    : undefined,
})))

const activeIndex = computed(() => {
  if (route.path.startsWith('/plugins')) {
    if (route.name === 'plugins')
      return '/plugins'
    const view = pluginPageViews.value.find(isPluginViewActive)
    return view
      ? `plugin:${view.target.instanceId}`
      : 'plugins'
  }
  return navItems.value.find(item => item.index !== '/' && route.path.startsWith(item.index))?.index ?? '/'
})

function isPluginViewActive(view: PluginManagementView) {
  return route.name === 'plugin-page' && route.params.instanceId === view.target.instanceId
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
  // 路由守卫可能取消跳转，菜单保持当前页，直到实际路由改变
  sidebar.value?.updateActiveIndex(activeIndex.value)
  let target: RouteLocationRaw = index
  if (index.startsWith('plugin:')) {
    const view = pluginPageViews.value.find(item => `plugin:${item.target.instanceId}` === index)
    const page = view?.pages[0]
    if (!view || !page)
      return
    target = pluginPageLocation(view, page)
  }
  const failure = await router.push(target)
  if (!failure || isNavigationFailure(failure, NavigationFailureType.duplicated))
    emit('navigate')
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
  <ZAside
    :width="isCollapsed ? '88px' : '251px'"
    class="z-20 relative h-full min-h-0 flex-col overflow-hidden rounded-e-(--z-layout-sider-border-radius) bg-(--z-layout-sider-bg) bg-(image:--z-layout-sider-bg-image) shadow-z-layout-sider motion-safe:transition-[width] duration-z-slow ease-z-enter"
    :class="mobile ? 'flex' : 'hidden min-[961px]:flex'"
  >
    <div class="mx-4 mt-6 flex h-12 shrink-0 items-center gap-3 motion-safe:transition-transform duration-z-slow ease-z-enter" :class="{ 'translate-x-1.5': isCollapsed }">
      <span class="relative -top-0.5 inline-flex size-11 shrink-0">
        <ZMotionIcon variant="brand" class="inline-flex size-full items-center justify-center rounded-z">
          <FestivalBrand :festival="themeStore.activeFestival" class="size-11" />
        </ZMotionIcon>
        <span v-if="clustered" class="absolute -right-0.5 -bottom-0.5 flex">
          <IconHintPopover
            :label="t('navigation.multiNodeDeployment')"
            placement="bottom"
            class="relative size-3 rounded-sm bg-z-primary text-z-text-light-solid ring-2 ring-(--z-layout-sider-bg) after:absolute after:-inset-1.5"
          >
            <Boxes class="size-2.5" aria-hidden="true" />
          </IconHintPopover>
        </span>
      </span>
      <div
        class="grid min-w-0 content-center overflow-hidden whitespace-nowrap motion-safe:transition-[opacity,translate] duration-z-base ease-z-enter"
        :class="{ '-translate-x-1.5 opacity-0': isCollapsed }"
        :inert="isCollapsed"
      >
        <div class="flex items-center gap-1.5">
          <strong class="text-base leading-[1.1] font-heavy text-z-text">Codex Proxy</strong>
          <span
            v-if="runningVersion?.channelLabel"
            class="shrink-0 rounded bg-z-warning-container-active px-1.25 text-[10px] leading-3.75 font-semibold text-z-warning-on-container"
          >
            {{ runningVersion.channelLabel }}
          </span>
        </div>
        <span class="mt-1.5 flex h-4.5 min-w-0 items-center gap-2">
          <span class="shrink-0 text-xs leading-none font-emphasis text-z-text-secondary"> Rust build </span>
          <span
            v-if="runningVersion && clustered"
            class="truncate rounded-z-sm bg-z-fill-quaternary px-1.5 font-mono text-[10px] font-bold text-z-text-secondary"
          >
            {{ runningVersion.short }}
          </span>
          <button
            v-else-if="runningVersion"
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
      </div>
    </div>
    <ZScrollbar class="my-6 min-h-0 w-full flex-1">
      <!-- 延迟显示名称，避免扫过图标时弹出提示。可操作的子菜单单独设置延迟。 -->
      <ZMenu
        ref="sidebar"
        class="w-full"
        :default-active="activeIndex"
        :collapse="isCollapsed"
        :show-timeout="menuShowTimeout"
        :hide-timeout="menuHideTimeout"
        :aria-label="t('navigation.mainLabel')"
        @select="handleSelect"
        @open="index => index === 'plugins' && pluginPageViews.length && preloadPluginPage()"
      >
        <template v-for="item in menuItems" :key="item.index">
          <div v-if="item.children" class="relative">
            <!-- 保留子菜单的标题和高度过渡，收起时由唯一入口接收鼠标和键盘操作。 -->
            <ZPopover
              v-if="item.shortcut"
              class="absolute inset-0 w-full"
              trigger="hover" role="tooltip" placement="right" :enterable="false"
              :show-after="menuShowTimeout" :hide-after="menuHideTimeout"
            >
              <template #reference="{ close }">
                <button
                  type="button"
                  class="w-full cursor-pointer rounded-z transition-colors duration-z-fast ease-z-standard outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-z-control-outline"
                  :class="{ 'hover:bg-z-menu-item-hover-bg': activeIndex !== item.shortcut.index }"
                  :aria-current="activeIndex === item.shortcut.index ? 'page' : undefined"
                  :aria-label="item.shortcut.label"
                  @click="close(); handleSelect(item.shortcut.index)"
                />
              </template>
              <span class="block px-3 py-2 text-z-sm whitespace-nowrap">{{ item.shortcut.label }}</span>
            </ZPopover>
            <ZSubMenu
              :index="item.index" class="relative" :inert="!!item.shortcut"
              :show-timeout="300" :hide-timeout="300"
            >
              <template #title>
                <component :is="item.icon" aria-hidden="true" />
                <span>{{ item.label }}</span>
              </template>
              <ZMenuItem v-for="child in item.children" :key="child.index" :index="child.index" v-bind="preload(child.view)">
                <component :is="child.icon" aria-hidden="true" />
                <template #title>
                  {{ child.label }}
                </template>
              </ZMenuItem>
            </ZSubMenu>
          </div>
          <ZMenuItem v-else :index="item.index">
            <component :is="item.icon" aria-hidden="true" />
            <template #title>
              {{ item.label }}
            </template>
          </ZMenuItem>
        </template>
      </ZMenu>
    </ZScrollbar>
    <div
      class="sidebar-actions relative mb-6 grid shrink-0 items-end justify-items-end rounded-z-lg bg-z-fill-quaternary"
      :class="{ 'is-collapsed': isCollapsed, 'has-update': hasUpdate }"
    >
      <span
        :inert="isCollapsed"
        class="absolute inset-s-2 top-1/2 inline-flex h-7 -translate-y-1/2 items-center gap-1.5 whitespace-nowrap rounded-lg bg-z-success-container px-2 text-xs leading-none font-emphasis text-z-success-on-container transition-opacity duration-z-fast"
        :class="{ 'opacity-0': isCollapsed }"
      >
        <i class="size-1.5 rounded-full bg-z-success" />
        {{ t('navigation.online') }}
      </span>

      <div v-if="hasUpdate" class="sidebar-action" style="--step: 4" :class="{ 'opacity-0': !isCollapsed }" :inert="!isCollapsed">
        <ZIconButton type="success" plain :aria-label="updateButtonLabel" @click="openSystemUpdate">
          <ArrowUpCircle :size="19" />
        </ZIconButton>
      </div>
      <div class="sidebar-action" style="--step: 3">
        <ZIconButton
          text
          :size="isCollapsed ? 'default' : 'small'"
          :aria-label="t('auth.signOut')"
          type="danger"
          :disabled="authStore.loading || !authStore.isAuthenticated"
          @click="handleLogout"
        >
          <LogOut :size="isCollapsed ? 19 : 18" />
        </ZIconButton>
      </div>
      <div class="sidebar-action" style="--step: 2">
        <ZIconButton text :size="isCollapsed ? 'default' : 'small'" :aria-label="themeToggleLabel" @click="toggleTheme($event)">
          <Sun v-if="effectiveTheme === 'dark'" :size="isCollapsed ? 19 : 18" />
          <Moon v-else :size="isCollapsed ? 19 : 18" />
        </ZIconButton>
      </div>
      <div class="sidebar-action" style="--step: 1">
        <AppLanguageMenu text :size="isCollapsed ? 'default' : 'small'" />
      </div>
      <div class="sidebar-action" style="--step: 0">
        <ZIconButton v-if="mobile" text size="small" :aria-label="t('navigation.sidebar.close')" @click="emit('close')">
          <PanelLeftClose :size="18" />
        </ZIconButton>
        <ZIconButton
          v-else
          text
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
  </ZAside>
</template>

<style scoped>
/* 以末尾的切换按钮为基准，其他按钮从左侧移到上方，过渡中不切换布局。 */
.sidebar-actions {
  --stride: calc(var(--z-control-height) + 0.25rem);
  margin-inline: 1rem;
  height: 2.75rem;
  padding: 0.375rem 0.5rem;
  transition:
    height var(--z-motion-slow) var(--z-ease-enter),
    margin-inline var(--z-motion-slow) var(--z-ease-enter),
    padding var(--z-motion-slow) var(--z-ease-enter);
}

.sidebar-actions.is-collapsed {
  margin-inline: calc(2.5rem - var(--z-control-height) / 2);
  height: calc(4 * var(--stride) + 0.25rem);
  padding: 0.25rem;
}

.sidebar-actions.is-collapsed.has-update {
  height: calc(5 * var(--stride) + 0.25rem);
}

.sidebar-action {
  grid-area: 1 / 1;
  display: grid;
  place-items: center;
  grid-template: minmax(0, 1fr) / minmax(0, 1fr);
  width: 2rem;
  height: 2rem;
  position: relative;
  inset-inline-end: calc(2.25rem * var(--step));
  bottom: 0;
  transition:
    inset-inline-end var(--z-motion-slow) var(--z-ease-enter),
    bottom var(--z-motion-slow) var(--z-ease-enter),
    width var(--z-motion-slow) var(--z-ease-enter),
    height var(--z-motion-slow) var(--z-ease-enter),
    opacity var(--z-motion-fast) var(--z-ease-enter);
}

.is-collapsed .sidebar-action {
  width: var(--z-control-height);
  height: var(--z-control-height);
  inset-inline-end: 0;
  bottom: calc(var(--stride) * var(--step));
}
</style>
