import type { Component, VNode } from 'vue'
import loaders from 'virtual:platform-icons'
import { defineAsyncComponent, defineComponent, h } from 'vue'

export const platformIconOptions = Object.entries(loaders).map(([value, { label }]) => ({ value, label }))
const components = new Map<string, Component>()

// 图标库在 SVG 内写入品牌名。名称由外层控件提供，避免悬停在图形上时出现第二个提示。
function removeIconTitle({ el }: VNode) {
  if (el instanceof SVGElement)
    el.querySelectorAll('title').forEach(title => title.remove())
}

export function platformIcon(name: string) {
  if (!Object.hasOwn(loaders, name))
    return undefined
  let component = components.get(name)
  if (!component) {
    const icon = defineAsyncComponent(loaders[name].load)
    component = defineComponent(() => () => h(icon, { 'aria-hidden': true, 'onVnodeMounted': removeIconTitle }))
    components.set(name, component)
  }
  return component
}
