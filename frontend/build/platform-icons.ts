import type { Plugin } from 'vite'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { toc } from '@lobehub/icons-vue/es/toc'

export function platformIcons(): Plugin {
  const id = 'virtual:platform-icons'
  const fileName = 'platform-icons.json'
  const source = JSON.stringify(toc.map(item => item.id))
  return {
    name: 'platform-icons',
    configureServer(server) {
      // 独立启动的开发网关也从部署约定的静态目录校验选择
      const directory = join(server.config.root, 'dist')
      mkdirSync(directory, { recursive: true })
      writeFileSync(join(directory, fileName), source)
    },
    resolveId(source) {
      if (source === id)
        return `\0${id}`
    },
    load(source) {
      if (source !== `\0${id}`)
        return
      const entries = toc.map(({ id: name, fullTitle }) =>
        `${JSON.stringify(name)}: { label: ${JSON.stringify(fullTitle)}, load: () => import(${JSON.stringify(`@lobehub/icons-vue/es/${name}/components/Mono`)}) }`,
      )
      return `export default { ${entries.join(',')} }`
    },
    generateBundle() {
      // 同一批实际打包的单色图标供管理 API 校验
      this.emitFile({
        type: 'asset',
        fileName,
        source,
      })
    },
  }
}
