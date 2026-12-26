import type { RequestOptions } from '../../request'
import request from '../../request'

export interface BackupSettingsView {
  storageRevision: number
  storageBackend: 's3' | 'gcs'
  endpoint: string | null
  region: string | null
  bucket: string | null
  accessKeyId: string | null
  secretConfigured: boolean
  prefix: string | null
  forcePathStyle: boolean
  verified: boolean
  scheduleEnabled: boolean
  cronExpression: string | null
  retentionDays: number
  retentionCount: number
  nextRunAt: string | null
  nextRunAtDisplay: string | null
  lastVerifiedAt: string | null
  lastVerifiedAtDisplay: string | null
  updatedAt: string
  updatedAtDisplay: string
}

interface S3StoragePayload {
  storageBackend: 's3'
  storageRevision: number
  endpoint: string
  region: string
  bucket: string
  accessKeyId: string
  secretAccessKey?: string
  prefix: string
  forcePathStyle: boolean
}

interface GcsStoragePayload {
  storageBackend: 'gcs'
  storageRevision: number
  bucket: string
  prefix?: string
}

export type UpdateBackupStoragePayload = S3StoragePayload | GcsStoragePayload

export interface UpdateBackupSchedulePayload {
  storageRevision: number
  scheduleEnabled: boolean
  cronExpression: string
  retentionDays: number
  retentionCount: number
}

export interface ConnectionTestResult {
  storageRevision: number
  ok: boolean
  stage: string
  code: string | null
  message: string
}

export type BackupTriggerKind = 'manual' | 'scheduled'
export type BackupStatus
  = | 'queued'
    | 'dumping'
    | 'uploading'
    | 'completed'
    | 'failed'
    | 'deleting'

export interface BackupRecord {
  id: string
  triggerKind: BackupTriggerKind
  status: BackupStatus
  scheduledAt: string | null
  scheduledAtDisplay: string | null
  objectKey: string
  sizeBytes: number | null
  sha256: string | null
  attemptCount: number
  errorCode: string | null
  errorMessage: string | null
  startedAt: string | null
  startedAtDisplay: string | null
  completedAt: string | null
  completedAtDisplay: string | null
  expiresAt: string | null
  expiresAtDisplay: string | null
  createdAt: string
  createdAtDisplay: string
  updatedAt: string
  updatedAtDisplay: string
}

export interface BackupRecordPage {
  items: BackupRecord[]
  page: {
    page: number
    pageSize: number
    total: number
    totalPages: number
  }
}

export interface BackupRecordsParams {
  page: number
  pageSize: number
  status?: BackupStatus
  trigger?: BackupTriggerKind
}

export interface DownloadUrlResult {
  url: string
  fileName: string
  expiresInSeconds: number
}

interface BackupIdParam {
  backupId: string
}

export function getBackupSettings() {
  return request<BackupSettingsView>({
    url: '/api/admin/settings/backups',
    method: 'GET',
  })
}

export function updateBackupStorage(data: UpdateBackupStoragePayload) {
  return request<BackupSettingsView>({
    url: '/api/admin/settings/backups/storage/update',
    method: 'POST',
    data,
  })
}

export function testBackupStorage(storageRevision: number) {
  return request<ConnectionTestResult>({
    url: '/api/admin/settings/backups/storage/test',
    data: { storageRevision },
    method: 'POST',
  })
}

export function updateBackupSchedule(data: UpdateBackupSchedulePayload) {
  return request<BackupSettingsView>({
    url: '/api/admin/settings/backups/schedule/update',
    method: 'POST',
    data,
  })
}

export function getBackupRecords(data: BackupRecordsParams, options: RequestOptions = {}) {
  return request<BackupRecordPage>({
    url: '/api/admin/settings/backups/records',
    method: 'GET',
    params: data,
    ...options,
  })
}

export function createBackup() {
  return request<BackupRecord>({
    url: '/api/admin/settings/backups/create',
    method: 'POST',
  })
}

export function getBackupDownloadUrl(data: BackupIdParam) {
  return request<DownloadUrlResult>({
    url: '/api/admin/settings/backups/download-url',
    method: 'POST',
    data,
  })
}

export function deleteBackup(data: BackupIdParam) {
  return request<BackupRecord>({
    url: '/api/admin/settings/backups/delete',
    method: 'POST',
    data,
  })
}
