// @env node
import antfu from '@antfu/eslint-config'
import vueI18n from '@intlify/eslint-plugin-vue-i18n'

export default antfu(
  {
    type: 'app',
    ignores: [
      'src/api/generated/**',
      '**/dist/**',
      '**/coverage/**',
      '**/pnpm-workspace.yaml',
    ],
    formatters: {
      css: true,
      html: true,
      markdown: 'prettier',
    },
    stylistic: {
      indent: 2,
      quotes: 'single',
    },
    typescript: true,
    vue: {
      a11y: true,
    },
  },
  {
    files: ['**/*.vue'],
    rules: {
      'vue/html-closing-bracket-newline': [
        'error',
        {
          singleline: 'never',
          multiline: 'always',
        },
      ],
      'vue/multiline-html-element-content-newline': [
        'error',
        {
          ignores: ['pre', 'textarea'],
          ignoreWhenEmpty: true,
          allowEmptyLines: false,
        },
      ],
      'vue/mustache-interpolation-spacing': ['error', 'always'],
    },
  },
  ...vueI18n.configs.base,
  {
    settings: {
      'vue-i18n': {
        localeDir: {
          pattern: './src/i18n/locales/*/*.json',
          localeKey: 'path',
          localePattern: /\/locales\/(?<locale>[^/]+)\//,
        },
        messageSyntaxVersion: '^11.0.0',
      },
    },
    rules: {
      '@intlify/vue-i18n/no-missing-keys': 'error',
      '@intlify/vue-i18n/no-missing-keys-in-other-locales': 'error',
      '@intlify/vue-i18n/no-duplicate-keys-in-locale': 'error',
      '@intlify/vue-i18n/valid-message-syntax': 'error',
      '@intlify/vue-i18n/valid-plural-forms': 'error',
      '@intlify/vue-i18n/no-unused-keys': [
        'error',
        {
          extensions: ['.ts', '.vue'],
        },
      ],
    },
  },
  {
    // 由公开契约检查动态路径、缺漏和占位参数
    files: ['src/i18n/locales/*/errors.json'],
    rules: {
      '@intlify/vue-i18n/no-unused-keys': 'off',
    },
  },
)
