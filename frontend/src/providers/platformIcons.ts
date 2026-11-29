import type { Component } from 'vue'
import loaders from 'virtual:platform-icons'
import { defineAsyncComponent } from 'vue'

export const platformIconOptions = Object.entries(loaders).map(([value, { label }]) => ({ value, label }))
const components = new Map<string, Component>()

export function platformIcon(name: string) {
  if (!Object.hasOwn(loaders, name))
    return undefined
  let component = components.get(name)
  if (!component) {
    component = defineAsyncComponent(loaders[name].load)
    components.set(name, component)
  }
  return component
}
