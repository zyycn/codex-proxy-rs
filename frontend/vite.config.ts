import { fileURLToPath, URL } from 'node:url'
import CodexProxyUI from '@codex-proxy/ui/vite'
import VueI18n from '@intlify/unplugin-vue-i18n/vite'
import tailwindcss from '@tailwindcss/vite'
import vue from '@vitejs/plugin-vue'
import { defineConfig, loadEnv } from 'vite'
import { consoleBanner } from './build/console-banner.ts'
import { platformIcons } from './build/platform-icons.ts'
import { pluginBridge } from './build/plugin-bridge.ts'

function isUiVendor(id: string) {
  // 样式随入口统一压缩，语言包在挂载前加载，不应依赖异步组件
  return /node_modules\/(?:@codex-proxy\/ui|@lucide\/vue|@vueuse|gsap|axios|es-toolkit|semver|sortablejs)\//.test(id)
    && !id.endsWith('.css') && !id.includes('/locale/lang/')
}

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, fileURLToPath(new URL('.', import.meta.url)), 'CPR_WEB_BASE_PATH')
  const sourceUi = mode === 'source'
  const uiRoot = new URL('../modules/ui/', import.meta.url)

  return {
    base: env.CPR_WEB_BASE_PATH || '/',
    plugins: [
      vue(),
      VueI18n({
        include: fileURLToPath(new URL('./src/i18n/locales/**/*.json', import.meta.url)),
      }),
      tailwindcss(),
      CodexProxyUI({
        source: sourceUi ? uiRoot : undefined,
      }),
      platformIcons(),
      pluginBridge(),
      consoleBanner(),
    ],
    resolve: {
      alias: {
        '@': fileURLToPath(new URL('./src', import.meta.url)),
      },
    },
    server: {
      port: 5173,
      proxy: {
        '/dev': {
          target: 'http://127.0.0.1:8080',
          changeOrigin: true,
          cookiePathRewrite: { '/api/auth': '/dev/api/auth' },
          rewrite: path => path.replace(/^\/dev/, ''),
        },
      },
    },
    build: {
      outDir: sourceUi ? 'node_modules/.vite/source-dist' : 'dist',
      assetsDir: 'assets',
      license: { fileName: 'THIRD_PARTY_LICENSES.md' },
      chunkSizeWarningLimit: 600,
      rolldownOptions: {
        checks: {
          invalidAnnotation: false,
        },
        output: {
          codeSplitting: {
            groups: [
              // 先提取 zrender，避免被依赖它的 ECharts 一并收走
              {
                name: 'zrender',
                test: /node_modules\/zrender\//,
              },
              {
                name: 'echarts',
                test: /node_modules\/echarts\//,
              },
              {
                name: 'vue-vendor',
                test: /node_modules\/(?:vue|@vue|vue-router|pinia|pinia-plugin-persistedstate|vue-i18n|@intlify)\//,
              },
              // 分开首屏和路由按需使用的 UI 依赖，避免首屏加载整套组件
              {
                name: 'ui-vendor',
                test: isUiVendor,
                tags: ['$initial'],
              },
              {
                name: 'ui-vendor-async',
                test: isUiVendor,
              },
              // 品牌图标按需分批加载，避免每个图标单独发起请求
              {
                name: 'platform-icons',
                test: /node_modules\/@lobehub\/icons-vue\//,
                maxSize: 128 * 1024,
              },
              {
                name: 'shared',
                test: /\/src\/(?:composables|utils)\//,
                minShareCount: 2,
                includeDependenciesRecursively: false,
              },
            ],
          },
        },
      },
    },
  }
})
