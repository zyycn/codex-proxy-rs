/// <reference types="vite/client" />

declare module '@fontsource-variable/inter'
declare module '@fontsource-variable/jetbrains-mono'

declare module 'virtual:plugin-bridge-source' {
  const source: string
  export default source
}

declare module 'virtual:platform-icons' {
  const icons: Record<string, { label: string, load: () => Promise<{ default: import('vue').Component }> }>
  export default icons
}
