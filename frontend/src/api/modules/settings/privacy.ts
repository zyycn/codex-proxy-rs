import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type {
  CodexPrivacyPolicyOutput as CodexPrivacyPolicy,
  PrivacyAction,
  PrivacyRuleOutput as PrivacyRule,
  PrivacyScope,
  PrivacyStepOutput as PrivacyStep,
} from '../../generated/admin'

export type PrivacyPreviewResult = Contract.PreviewPrivacyResponse
export type PrivacySample = Omit<PrivacyPreviewResult, 'outcomes'>
export type JsonValue = PrivacySample['body']

export function previewPrivacyPolicy(data: Contract.PreviewPrivacyBody, options: RequestOptions = {}) {
  return request<PrivacyPreviewResult>({
    ...adminRoutes.preview_privacy,
    data,
    ...options,
  })
}
