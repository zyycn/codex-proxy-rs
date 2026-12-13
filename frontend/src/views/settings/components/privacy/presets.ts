import type { PrivacyAction, PrivacyRule, PrivacySample, PrivacyScope, PrivacyStep } from '@/api'
import { cloneDeep } from 'es-toolkit'
import { computed } from 'vue'
import { t } from '@/i18n'

export const scopes = computed<{ value: PrivacyScope, label: string }[]>(() => ([
  {
    value: 'turn_metadata',
    label: t('settings.privacy.presets.turnMetadata'),
  },
  {
    value: 'desktop_git_context',
    label: t('settings.privacy.presets.desktopGitInformation'),
  },
  {
    value: 'environment_text',
    label: t('settings.privacy.presets.automaticEnvironmentContext'),
  },
  {
    value: 'request_body',
    label: t('settings.privacy.presets.specifyRequestFields'),
  },
  {
    value: 'request_header',
    label: t('settings.privacy.presets.specifyRequestHeader'),
  },
]))
export const actions = computed<{ value: PrivacyAction, label: string }[]>(() => ([
  {
    value: 'anonymize_project',
    label: t('settings.privacy.presets.anonymizeProject'),
  },
  {
    value: 'regex_replace',
    label: t('settings.privacy.presets.regularReplacement'),
  },
  {
    value: 'set_value',
    label: t('settings.privacy.presets.fixedValue'),
  },
  {
    value: 'rename_key',
    label: t('settings.privacy.presets.fieldNameReplacement'),
  },
  {
    value: 'remove_field',
    label: t('settings.privacy.presets.deleteFieldArrayItem'),
  },
]))
const workspaceGit = {
  remotes: '$.workspaces.*.associated_remote_urls',
  commit: '$.workspaces.*.latest_git_commit_hash',
  changes: '$.workspaces.*.has_changes',
}
const remoteUrl = `${workspaceGit.remotes}.*`

export const fieldsByScope = computed<Partial<Record<PrivacyScope, { value: string, label: string }[]>>>(() => ({
  turn_metadata: [
    {
      value: '',
      label: t('settings.privacy.presets.customFieldPath'),
    },
    {
      value: '$.workspaces',
      label: t('settings.privacy.presets.workspacePathKey'),
    },
    {
      value: '$.workspace_kind',
      label: t('settings.privacy.presets.workspaceKind'),
    },
    {
      value: workspaceGit.remotes,
      label: t('settings.privacy.presets.gitRemoteCollection'),
    },
    {
      value: remoteUrl,
      label: t('settings.privacy.presets.gitRemoteAddress'),
    },
    {
      value: workspaceGit.commit,
      label: t('settings.privacy.presets.gitCommitId'),
    },
    {
      value: workspaceGit.changes,
      label: t('settings.privacy.presets.gitChanges'),
    },
    {
      value: '$.prediction_source_thread_id',
      label: t('settings.privacy.presets.predictionSourceThreadId'),
    },
    {
      value: '$.prediction_source_turn_id',
      label: t('settings.privacy.presets.predictionSourceTurnId'),
    },
  ],
  desktop_git_context: [
    {
      value: '',
      label: t('settings.privacy.presets.customFieldPath'),
    },
    {
      value: '$.*',
      label: t('settings.privacy.presets.gitSnapshotFields'),
    },
    {
      value: '$.remotes',
      label: t('settings.privacy.presets.gitRemoteCollection'),
    },
    {
      value: '$.remotes[*].fetchUrl',
      label: t('settings.privacy.presets.gitRemoteAddress'),
    },
    {
      value: '$.headCommitSha',
      label: t('settings.privacy.presets.gitCommitId'),
    },
    {
      value: '$.worktreeId',
      label: t('settings.privacy.presets.workspaceFingerprint'),
    },
  ],
  request_body: [
    {
      value: '',
      label: t('settings.privacy.presets.customFieldPath'),
    },
    {
      value: '$.client_metadata.ws_request_header_oai_client_session',
      label: t('settings.privacy.presets.wsClientSession'),
    },
  ],
}))

export function newStep(): PrivacyStep {
  return {
    scope: 'turn_metadata',
    selector: remoteUrl,
    action: 'regex_replace',
    pattern: '',
    replacement: '',
    value: '',
    replaceAll: true,
    caseInsensitive: false,
    multiLine: false,
  }
}

export function newRule(): PrivacyRule {
  return {
    id: Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join(''),
    name: '',
    enabled: false,
    steps: [
      newStep(),
    ],
  }
}

function removeField(scope: PrivacyScope, selector: string): Partial<PrivacyStep> {
  return {
    scope,
    selector,
    action: 'remove_field',
    pattern: null,
  }
}

const gitMetadataSteps = [
  removeField('turn_metadata', workspaceGit.remotes),
  removeField('turn_metadata', workspaceGit.commit),
  removeField('turn_metadata', workspaceGit.changes),
  // 只清空自动 Git 快照，保留消息位置和工具输出结构
  removeField('desktop_git_context', '$.*'),
]

// 化名从原始路径派生，用户名替换不能改变其身份输入
const workspaceSteps: Partial<PrivacyStep>[] = [
  {
    scope: 'turn_metadata',
    selector: '$.workspaces',
    action: 'anonymize_project',
    pattern: null,
  },
  {
    scope: 'turn_metadata',
    selector: '$.workspaces',
    action: 'rename_key',
    pattern: String.raw`(?i)^((?:[a-z]:)?[/\\](?:home|users)[/\\])[^/\\]+([/\\])`,
    replacement: `\${1}user\${2}`,
  },
  ...gitMetadataSteps,
]

export const presets = computed<{ key: string, name: string, steps: Partial<PrivacyStep>[] }[]>(() => ([
  {
    key: 'session-workspace',
    name: t('settings.privacy.presets.anonymizeWorkspace'),
    steps: workspaceSteps,
  },
  {
    key: 'git-metadata',
    name: t('settings.privacy.presets.clearGitMetadata'),
    steps: gitMetadataSteps,
  },
  {
    key: 'workspace',
    name: t('settings.privacy.presets.unifyWorkspaceInformation'),
    steps: [
      // 只改写附加元数据中的路径，正文路径供本地工具执行使用
      {
        scope: 'turn_metadata',
        selector: '$.workspaces',
        action: 'rename_key',
        pattern: String.raw`(?i)^((?:[a-z]:)?[/\\](?:home|users)[/\\])[^/\\]+`,
        replacement: `\${1}user`,
      },
      {
        scope: 'turn_metadata',
        selector: remoteUrl,
        action: 'regex_replace',
        pattern: String.raw`(?i)^((?:(?:https?|ssh|git)://[^/?#]+/|[^/@:\s]+@[^/:\s]+:))[^/?#]+/([^/?#]+)(/?)$`,
        replacement: `\${1}alex/\${2}\${3}`,
      },
    ],
  },
]))

export function createPreset(key: string): PrivacyRule {
  const preset = presets.value.find(item => item.key === key)!
  return {
    ...newRule(),
    name: preset.name,
    steps: preset.steps.map(step => ({
      ...newStep(),
      ...cloneDeep(step),
    })),
  }
}

// 样本合并不同请求的可选字段，便于分别预览规则，仓库、路径与标识均为虚构
const metadata = {
  workspace_kind: 'project',
  workspaces: {
    '/home/alex/projects/demo': {
      associated_remote_urls: { origin: 'https://git.example.invalid/private-org/repo.git', public: 'git@git.example.invalid:public/repo.git' },
      latest_git_commit_hash: 'a'.repeat(40),
      has_changes: true,
    },
  },
  prediction_source_thread_id: 'example-source-thread',
  prediction_source_turn_id: 'example-source-turn',
  request_kind: 'turn',
}
const desktopGit = {
  schemaVersion: 1,
  phase: 'before_turn_request',
  hostId: 'local',
  sessionId: 'example-session',
  threadId: 'example-thread',
  clientUserMessageId: 'example-message',
  appVersion: '26.1007.21434',
  appServerVersion: '0.162.0-alpha.17.2',
  status: 'partial',
  capturedAt: '2026-10-09T12:00:00Z',
  worktreeId: 'b'.repeat(40),
  headCommitSha: 'a'.repeat(40),
  branch: 'main',
  detached: false,
  upstream: { remoteName: 'origin', mergeRef: 'refs/heads/main', trackingRef: 'refs/remotes/origin/main' },
  remotes: [
    { name: 'origin', fetchUrl: 'https://git.example.invalid/private-org/repo.git' },
    { name: 'upstream', fetchUrl: 'ssh://git.example.invalid/public/repo.git' },
    { name: 'unavailable', fetchUrl: null, unavailableReason: 'unsafe_url' },
  ],
  remotesOmitted: 0,
}

function desktopContext(value: unknown): string {
  const text = JSON.stringify(value).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
  return `<environment_context><git source="app" trust="untrusted">${text}</git></environment_context>`
}

function contextMessage(text: string) {
  return {
    role: 'user',
    content: [
      { type: 'input_text', text },
    ],
  }
}

export function exampleRequest(): PrivacySample {
  const environment = '<environment_context>\n<cwd>/home/alex/projects/demo</cwd>\n<filesystem><workspace_roots><root>/home/alex/projects/demo</root></workspace_roots></filesystem>\n<timezone>Asia/Shanghai</timezone>\n</environment_context>'
  return {
    body: {
      input: [
        contextMessage(environment),
        {
          type: 'function_call_output',
          namespace: 'agent',
          name: 'codex_git_state',
          output: desktopContext(desktopGit),
        },
      ],
      client_metadata: {
        'x-codex-turn-metadata': JSON.stringify(metadata),
        'ws_request_header_oai_client_session': 'example-client-session',
      },
    },
    headers: {
      'session-id': ['example-session'],
      'x-codex-turn-metadata': [
        JSON.stringify(metadata),
      ],
    },
    turnMetadata: null,
  }
}
