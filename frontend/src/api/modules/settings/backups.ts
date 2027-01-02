import type * as Contract from '../../generated/admin'
import type { RequestOptions } from '../../request'
import { adminRoutes } from '../../generated/admin'
import request from '../../request'

export type BackupSettingsView = Contract.BackupSettingsResponse
export type UpdateBackupStoragePayload = Contract.UpdateBackupStorageBody
export type UpdateBackupSchedulePayload = Contract.UpdateBackupScheduleBody
export type ConnectionTestResult = Contract.TestBackupStorageResponse
export type BackupTriggerKind = Contract.BackupTriggerKind
export type BackupStatus = Contract.BackupStatus
export type BackupRecord = Contract.BackupRecordView
export type BackupRecordPage = Contract.BackupRecordsResponse
export type BackupRecordsParams = Contract.BackupRecordsQuery
export type DownloadUrlResult = Contract.DownloadBackupUrlResponse

export function getBackupSettings() {
  return request<BackupSettingsView>({
    ...adminRoutes.backup_settings,
  })
}

export function updateBackupStorage(data: UpdateBackupStoragePayload) {
  return request<Contract.UpdateBackupStorageResponse>({
    ...adminRoutes.update_backup_storage,
    data,
  })
}

export function testBackupStorage(data: Contract.TestBackupStorageBody) {
  return request<ConnectionTestResult>({
    ...adminRoutes.test_backup_storage,
    data,
  })
}

export function updateBackupSchedule(data: UpdateBackupSchedulePayload) {
  return request<Contract.UpdateBackupScheduleResponse>({
    ...adminRoutes.update_backup_schedule,
    data,
  })
}

export function getBackupRecords(data: BackupRecordsParams, options: RequestOptions = {}) {
  return request<BackupRecordPage>({
    ...adminRoutes.backup_records,
    params: data,
    ...options,
  })
}

export function createBackup() {
  return request<Contract.CreateBackupResponse>({
    ...adminRoutes.create_backup,
  })
}

export function getBackupDownloadUrl(data: Contract.DownloadBackupUrlBody) {
  return request<DownloadUrlResult>({
    ...adminRoutes.download_backup_url,
    data,
  })
}

export function deleteBackup(data: Contract.DeleteBackupBody) {
  return request<Contract.DeleteBackupResponse>({
    ...adminRoutes.delete_backup,
    data,
  })
}
