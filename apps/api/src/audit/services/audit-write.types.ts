import type { UpdateAuditLogInternalDto } from '../dto/update-audit-log-internal.dto'
import type { AuditLog } from '../entities/audit-log.entity'

export interface AuditWriteSink {
  insert(log: AuditLog): Promise<void>
  completeHandler(id: string, update: UpdateAuditLogInternalDto): Promise<void>
  completeResponse(id: string, update: UpdateAuditLogInternalDto): Promise<void>
  renewLease(id: string, initial?: boolean): Promise<void>
}

export type AuditWriteTelemetryEvent =
  | { type: 'dropped'; commandType: string; count: number }
  | { type: 'statement-failure'; commandType: string }
  | { type: 'folded'; foldType: string; count: number }
  | { type: 'flush'; size: number; latencyMs: number }

export interface AuditWriteSnapshot {
  queueDepth: number
  oldestCommandAgeMs: number
}
