import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type AccountResetCredit = Contract.AccountResetCreditView
export type AccountResetCreditsResponse = Contract.AccountResetCreditsResponse
export type AccountResetCreditResultResponse = Contract.ConsumeAccountResetCreditResponse
export type AccountResetCreditAutomation = Contract.AccountResetCreditAutomationResponse

export function getAccountResetCredits(params: Contract.AccountResetCreditsQuery, options: RequestOptions = {}) {
  return request<AccountResetCreditsResponse>({
    ...adminRoutes.account_reset_credits,
    params,
    ...options,
  })
}

export function consumeAccountResetCredit(data: Contract.ConsumeAccountResetCreditBody, options: RequestOptions = {}) {
  return request<AccountResetCreditResultResponse>({
    ...adminRoutes.consume_account_reset_credit,
    data,
    ...options,
  })
}

export function getAccountResetCreditAutomation(params: Contract.AccountResetCreditAutomationQuery, options: RequestOptions = {}) {
  return request<AccountResetCreditAutomation>({
    ...adminRoutes.account_reset_credit_automation,
    params,
    ...options,
  })
}

export function setAccountResetCreditAutomation(data: Contract.SetAccountResetCreditAutomationBody, options: RequestOptions = {}) {
  return request<Contract.SetAccountResetCreditAutomationResponse>({
    ...adminRoutes.set_account_reset_credit_automation,
    data,
    ...options,
  })
}
