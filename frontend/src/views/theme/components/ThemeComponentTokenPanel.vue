<script setup lang="ts">
import type { Theme, ThemeComponentOverrides, ThemeTokenName } from '@codex-proxy/ui/theme'

import type { Component } from 'vue'
import type { ThemeEditorComponent } from '../composables/useThemeEditor'
import { supportsThemeTokenAlpha } from '@codex-proxy/ui/theme'
import {
  AppWindow,
  Compass,
  CreditCard,
  FormInput,
  LayoutPanelLeft,
  MousePointerClick,
  TableProperties,
} from '@lucide/vue'

import { computed } from 'vue'
import { useI18n } from 'vue-i18n'

import ThemeColorTokenField from './ThemeColorTokenField.vue'
import ThemeNumberTokenField from './ThemeNumberTokenField.vue'
import ThemeTextTokenField from './ThemeTextTokenField.vue'

const props = defineProps<{
  defaults: Theme['tokens']
  resolved: Theme
  query: string
}>()

const emit = defineEmits<{
  change: [name: ThemeTokenName, value: string]
  reset: [name: ThemeTokenName]
  componentNumber: [key: keyof ThemeComponentOverrides, value: number, name: ThemeTokenName]
  resetComponentNumber: [key: keyof ThemeComponentOverrides]
}>()

const { t } = useI18n({ useScope: 'global' })

interface ComponentOption {
  id: ThemeEditorComponent
  label: string
  description: string
  icon: Component
}

interface TokenField {
  name: ThemeTokenName
  label: string
  description: string
}

type EditableToken = TokenField & (
  | { kind: 'color' }
  | { kind: 'shadow' }
  | { kind: 'number', componentKey: keyof ThemeComponentOverrides, min: number, max: number }
)

const component = defineModel<ThemeEditorComponent>({ required: true })

const components = computed<readonly ComponentOption[]>(() => ([
  {
    id: 'action',
    label: 'Action',
    description: t('appearance.preview.components.buttonsAndActions'),
    icon: MousePointerClick,
  },
  {
    id: 'form',
    label: 'Form',
    description: t('appearance.preview.components.formsAndInput'),
    icon: FormInput,
  },
  {
    id: 'surface',
    label: 'Surface',
    description: t('appearance.componentTokens.cardsAndContainers'),
    icon: CreditCard,
  },
  {
    id: 'data',
    label: 'Data Display',
    description: t('appearance.componentTokens.dataDisplay'),
    icon: TableProperties,
  },
  {
    id: 'navigation',
    label: 'Navigation',
    description: t('appearance.componentTokens.navigation'),
    icon: Compass,
  },
  {
    id: 'layout',
    label: 'Layout',
    description: t('appearance.componentTokens.layoutAndScrolling'),
    icon: LayoutPanelLeft,
  },
]))

function color(name: ThemeTokenName, label: string, description: string): EditableToken {
  return {
    name,
    label,
    description,
    kind: 'color',
  }
}

function shadow(name: ThemeTokenName, label: string, description: string): EditableToken {
  return {
    name,
    label,
    description,
    kind: 'shadow',
  }
}

function radius(name: ThemeTokenName, label: string, componentKey: keyof ThemeComponentOverrides, description: string = componentKey): EditableToken {
  return {
    name,
    label,
    description,
    kind: 'number',
    componentKey,
    min: 0,
    max: 32,
  }
}

const tokenCatalog = computed<Record<ThemeEditorComponent, readonly EditableToken[]>>(() => ({
  action: [
    color('button-primary-color', t('appearance.componentTokens.mainButtonText'), 'primaryColor'),
    color('button-primary-bg', t('appearance.componentTokens.mainButtonBackground'), 'primaryBg'),
    color('button-primary-hover-bg', t('appearance.componentTokens.mainButtonHover'), 'primaryHoverBg'),
    color('button-primary-active-bg', t('appearance.componentTokens.mainButtonActive'), 'primaryActiveBg'),
    color('button-secondary-bg', t('appearance.componentTokens.secondaryButtonBackground'), 'secondaryBg'),
    color('button-secondary-hover-bg', t('appearance.componentTokens.secondaryButtonHover'), 'secondaryHoverBg'),
    color('button-secondary-active-bg', t('appearance.componentTokens.secondaryButtonActive'), 'secondaryActiveBg'),
    color('icon-button-secondary-bg', t('appearance.componentTokens.secondaryIconButtonBackground'), 'secondaryBg'),
    color('icon-button-secondary-hover-bg', t('appearance.componentTokens.secondaryIconButtonHover'), 'secondaryHoverBg'),
    color('icon-button-secondary-active-bg', t('appearance.componentTokens.secondaryIconButtonActive'), 'secondaryActiveBg'),
    shadow('button-shadow', t('appearance.componentTokens.solidButtonShadow'), 'solidButtonShadow'),
    shadow('button-active-shadow', t('appearance.componentTokens.solidButtonActiveShadow'), 'solidButtonActiveShadow'),
  ],
  form: [
    color('switch-unchecked-bg', t('appearance.componentTokens.switchUncheckedBg'), 'switchUncheckedBg'),
    color('input-tag-bg', t('appearance.componentTokens.inputTagBg'), 'inputTagBg'),
    color('input-bg', t('appearance.componentTokens.inputBoxBackground'), 'controlBg'),
    color('input-hover-bg', t('appearance.componentTokens.inputBoxHover'), 'hoverBg'),
    color('input-active-bg', t('appearance.componentTokens.inputBoxActive'), 'activeBg'),
    shadow('input-shadow', t('appearance.componentTokens.inputBoxShadow'), 'shadow'),
    shadow('input-hover-shadow', t('appearance.componentTokens.inputBoxHoverShadow'), 'hoverShadow'),
    shadow('input-active-shadow', t('appearance.componentTokens.inputBoxFocusOuterCircle'), 'activeShadow'),
    color('input-error-active-bg', t('appearance.componentTokens.inputErrorActiveBg'), 'inputErrorActiveBg'),
    shadow('input-error-active-shadow', t('appearance.componentTokens.inputErrorActiveShadow'), 'inputErrorActiveShadow'),
    color('segmented-track-bg', t('appearance.componentTokens.segmentedTrackBg'), 'segmentedTrackBg'),
    color('segmented-selected-bg', t('appearance.componentTokens.segmentedSelectedBg'), 'segmentedSelectedBg'),
    shadow('segmented-selected-shadow', t('appearance.componentTokens.segmentedSelectedShadow'), 'segmentedSelectedShadow'),
    color('option-card-bg', t('appearance.componentTokens.optionCardBg'), 'optionCardBg'),
    color('option-card-hover-bg', t('appearance.componentTokens.optionCardHoverBg'), 'optionCardHoverBg'),
    color('option-card-selected-bg', t('appearance.componentTokens.optionCardSelectedBg'), 'optionCardSelectedBg'),
  ],
  surface: [
    color('card-bg', t('appearance.componentTokens.cardBackground'), 'colorBgContainer'),
    radius('card-border-radius', t('appearance.componentTokens.cardRoundedCorners'), 'cardBorderRadius', 'borderRadius'),
    shadow('card-shadow', t('appearance.componentTokens.cardShadow'), 'cardShadow'),
    color('modal-bg', t('appearance.componentTokens.popUpBackground'), 'contentBg'),
    radius('modal-border-radius', t('appearance.componentTokens.modalBorderRadius'), 'modalBorderRadius'),
    shadow('modal-shadow', t('appearance.componentTokens.modalShadow'), 'modalShadow'),
    color('popover-header-bg', t('appearance.componentTokens.floatingTitleBackground'), 'headerBg'),
    shadow('popover-shadow', t('appearance.componentTokens.popoverShadow'), 'popoverShadow'),
    radius('notification-border-radius', t('appearance.componentTokens.notificationBorderRadius'), 'notificationBorderRadius'),
  ],
  data: [
    {
      name: 'table-row-height',
      label: t('appearance.componentTokens.tableRowHeight'),
      kind: 'number',
      description: 'rowHeight',
      componentKey: 'tableRowHeight',
      min: 44,
      max: 84,
    },
    color('table-header-bg', t('appearance.componentTokens.headerBackground'), 'headerBg'),
    color('table-row-bg', t('appearance.componentTokens.lineBackground'), 'rowBg'),
    color('table-row-stripe-bg', t('appearance.componentTokens.zebraPatternBackground'), 'rowStripeBg'),
    color('table-row-hover-bg', t('appearance.componentTokens.rowHover'), 'rowHoverBg'),
    color('table-row-selected-bg', t('appearance.componentTokens.selectedRowBackground'), 'rowSelectedBg'),
    color('table-row-selected-hover-bg', t('appearance.componentTokens.selectRowHover'), 'rowSelectedHoverBg'),
    color('progress-remaining-color', t('appearance.componentTokens.progressTrack'), 'progressRemainingColor'),
    color('pagination-active-bg', t('appearance.componentTokens.paginationActiveBg'), 'paginationActiveBg'),
    color('pagination-active-color', t('appearance.componentTokens.paginationActiveColor'), 'paginationActiveColor'),
  ],
  navigation: [
    color('menu-item-hover-bg', t('appearance.componentTokens.menuItemHoverBg'), 'menuItemHoverBg'),
    color('menu-item-selected-bg', t('appearance.componentTokens.menuSelectionBackground'), 'itemSelectedBg'),
    shadow('menu-item-selected-shadow', t('appearance.componentTokens.menuItemSelectedShadow'), 'menuItemSelectedShadow'),
  ],
  layout: [
    color('brand-mark-bg', t('appearance.componentTokens.brandMarkBg'), 'brandMarkBg'),
    color('layout-sider-bg', t('appearance.componentTokens.sidebarBackground'), 'siderBg'),
    radius('layout-sider-border-radius', t('appearance.componentTokens.layoutSiderBorderRadius'), 'layoutSiderBorderRadius'),
    shadow('layout-sider-shadow', t('appearance.componentTokens.sidebarShadow'), 'siderShadow'),
    color('scrollbar-thumb-bg', t('appearance.componentTokens.scrollBarSlider'), 'scrollbarThumbBg'),
    color('scrollbar-thumb-hover-bg', t('appearance.componentTokens.scrollBarHover'), 'scrollbarThumbHoverBg'),
  ],
}))

const activeComponent = computed(() =>
  components.value.find(option => option.id === component.value) ?? components.value[0]!,
)
const visibleTokens = computed(() => tokenCatalog.value[component.value].filter((token) => {
  const query = props.query.trim().toLocaleLowerCase()
  return !query || `${token.label} ${token.name} ${token.description}`.toLocaleLowerCase().includes(query)
}))

function overridden(name: ThemeTokenName) {
  return props.resolved.tokens[name] !== props.defaults[name]
}

function numericTokenValue(name: ThemeTokenName) {
  return Number.parseFloat(props.resolved.tokens[name])
}
</script>

<template>
  <div class="grid gap-4">
    <section aria-labelledby="component-catalog-title">
      <div class="mb-2 flex items-center gap-2 px-1">
        <AppWindow class="size-3.5 text-z-primary-text" />
        <h3 id="component-catalog-title" class="m-0 text-z font-heavy text-z-text">
          {{ t('appearance.componentTokens.kindLabel') }}
        </h3>
      </div>
      <div class="grid grid-cols-2 gap-2" role="listbox" :aria-label="t('appearance.componentTokens.componentTokenComponentFamily')">
        <button
          v-for="option in components"
          :key="option.id"
          type="button"
          role="option"
          class="flex min-h-14 items-center gap-2.5 rounded-z-lg px-3 text-left outline-none transition-[background-color,box-shadow] duration-150 motion-reduce:transition-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
          :class="component === option.id ? 'bg-z-option-card-selected shadow-z-tertiary' : 'bg-z-option-card hover:bg-z-option-card-hover'"
          :aria-selected="component === option.id"
          @click="component = option.id"
        >
          <component :is="option.icon" class="size-4 shrink-0" :class="component === option.id ? 'text-z-primary-on-container' : 'text-z-text-tertiary'" />
          <span class="min-w-0">
            <strong class="block truncate text-z-xs font-bold text-z-text">{{ option.label }}</strong>
            <span class="mt-0.5 block text-[9px] font-emphasis text-z-text-quaternary">{{ option.description }}</span>
          </span>
        </button>
      </div>
    </section>

    <section class="grid gap-2" :aria-label="`${activeComponent.label} Component Token`">
      <template v-for="token in visibleTokens" :key="token.name">
        <ThemeColorTokenField
          v-if="token.kind === 'color'"
          :show-alpha="supportsThemeTokenAlpha(token.name)"
          :label="token.label"
          :token="token.description"
          :value="resolved.tokens[token.name]"
          :overridden="overridden(token.name)"
          @change="emit('change', token.name, $event)"
          @reset="emit('reset', token.name)"
        />
        <ThemeTextTokenField
          v-else-if="token.kind === 'shadow'"
          :label="token.label"
          :token="token.description"
          :value="resolved.tokens[token.name]"
          :overridden="overridden(token.name)"
          @change="emit('change', token.name, $event)"
          @reset="emit('reset', token.name)"
        />
        <ThemeNumberTokenField
          v-else
          :label="token.label"
          :token="token.description"
          :value="numericTokenValue(token.name)"
          :min="token.min"
          :max="token.max"
          :overridden="overridden(token.name)"
          @change="emit('componentNumber', token.componentKey, $event, token.name)"
          @reset="emit('resetComponentNumber', token.componentKey)"
        />
      </template>

      <div v-if="visibleTokens.length === 0" class="rounded-z-lg bg-z-fill-quaternary px-3 py-6 text-center text-z-xs font-emphasis text-z-text-quaternary">
        {{ t('appearance.componentTokens.noMatchingComponentToken') }}
      </div>
    </section>
  </div>
</template>
