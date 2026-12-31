/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { CopyButton } from '@/components/CopyButton'
import { Button } from '@/components/ui/button'
import { X } from '@/components/ui/icon'
import { ScrollArea } from '@/components/ui/scroll-area'
import { Separator } from '@/components/ui/separator'
import { Sheet, SheetContent, SheetHeader, SheetTitle } from '@/components/ui/sheet'
import { cn } from '@/lib/utils'
import { AuditLog } from '@boxlite-ai/api-client'
import type { ReactNode } from 'react'
import { CONSOLE_AUDIT_EVENTS, type ConsoleAuditTarget } from '../../../shared/audit-events'

/** Labels for request fields the API records; other fields fall back to their humanized key. */
const DETAIL_LABELS: Record<string, string> = {
  cpus: 'CPUs',
  memory_mib: 'Memory (MiB)',
  disk_size_gb: 'Disk (GB)',
  auto_stop: 'Auto-stop (s)',
  auto_delete: 'Auto-delete (s)',
  env: 'Environment variables',
  assignedRoleIds: 'Assigned roles',
  expiresAt: 'Expires',
}

function humanize(key: string): string {
  const words = key
    .replace(/_/g, ' ')
    .replace(/([a-z])([A-Z])/g, '$1 $2')
    .toLowerCase()
  return words.charAt(0).toUpperCase() + words.slice(1)
}

const EMPTY_LIST_LABEL_KEYS = new Set(['permissions', 'assignedRoleIds'])

function formatDetail(key: string, value: unknown): string | undefined {
  if (value === null || value === undefined) return undefined
  if (Array.isArray(value)) {
    if (value.length === 0) return EMPTY_LIST_LABEL_KEYS.has(key) ? 'None' : undefined
    return value.map((item) => (typeof item === 'object' ? JSON.stringify(item) : String(item))).join(', ')
  }
  // Masked maps such as env only carry meaningful keys.
  if (key === 'env' && typeof value === 'object') return Object.keys(value).join(', ')
  if (typeof value === 'object')
    return Object.entries(value)
      .map(([k, v]) => `${k}: ${typeof v === 'object' ? JSON.stringify(v) : String(v)}`)
      .join(', ')
  return String(value)
}

/** Request fields the AuditInterceptor stored, flattened into label/value rows. */
function getDetails(log: AuditLog): [string, string][] {
  const metadata = (log.metadata ?? {}) as Record<string, unknown>
  const hasBody = Boolean(metadata.body && typeof metadata.body === 'object' && !Array.isArray(metadata.body))
  const fields = (hasBody ? metadata.body : metadata) as Record<string, unknown>
  const hasRequestMetadata = hasBody || Object.keys(fields).length > 0
  const rows: [string, string][] = Object.entries(fields).flatMap(([key, value]) => {
    const formatted = formatDetail(key, value)
    return formatted === undefined ? [] : [[DETAIL_LABELS[key] ?? humanize(key), formatted]]
  })
  if (
    log.targetType === 'api_key' &&
    log.action === 'create' &&
    hasRequestMetadata &&
    fields.permissions === undefined
  ) {
    rows.push(['Permissions', 'Default'])
  }
  return rows
}

function consoleEvent(log: AuditLog) {
  return Object.hasOwn(CONSOLE_AUDIT_EVENTS, log.targetType ?? '')
    ? CONSOLE_AUDIT_EVENTS[log.targetType as ConsoleAuditTarget]
    : undefined
}

export function getActionLabel(log: AuditLog): string {
  const actions: Record<string, string> | undefined = consoleEvent(log)?.actions
  return actions?.[log.action] ?? log.action
}

export function getTargetLabel(log: AuditLog): string | undefined {
  return consoleEvent(log)?.label ?? log.targetType
}

type AuditResult = 'Succeeded' | 'Failed' | 'Unknown'

const RESULT_CLASS_NAMES: Record<AuditResult, string> = {
  Succeeded: 'text-success-foreground',
  Failed: 'text-destructive-foreground',
  Unknown: 'text-muted-foreground',
}

// A missing status means the request is still running; 0 means it ended without a recorded status.
export function getResult(log: AuditLog): AuditResult {
  if (!log.statusCode) return 'Unknown'
  return log.statusCode < 400 ? 'Succeeded' : 'Failed'
}

export function ResultLabel({ log, className }: { log: AuditLog; className?: string }) {
  const result = getResult(log)
  return <span className={cn(RESULT_CLASS_NAMES[result], className)}>{result}</span>
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex items-start justify-between gap-4">
      <span className="shrink-0 text-body text-muted-foreground">{label}</span>
      <div className="min-w-0 text-right text-body break-all">{children}</div>
    </div>
  )
}

function CopyableValue({ value, label }: { value: string; label: string }) {
  return (
    <div className="flex items-center justify-end gap-1 group/copy-button">
      <span className="font-mono">{value}</span>
      <CopyButton value={value} size="icon-xs" tooltipText={`Copy ${label}`} />
    </div>
  )
}

export function AuditLogDetailsSheet({
  log,
  timestampLocale,
  onOpenChange,
  onCloseAutoFocus,
}: {
  log: AuditLog | null
  timestampLocale?: string
  onOpenChange: (open: boolean) => void
  onCloseAutoFocus?: (event: Event) => void
}) {
  if (!log) return null

  const details = getDetails(log)
  const targetIdentifierLabel = log.targetType === 'api_key' ? 'API key name' : 'Target ID'
  const targetIdentifierCopyLabel = log.targetType === 'api_key' ? 'API key name' : 'target ID'

  return (
    <Sheet open onOpenChange={onOpenChange}>
      <SheetContent
        className="w-dvw sm:w-[520px] p-0 flex flex-col gap-0 [&>button]:hidden"
        side="right"
        onCloseAutoFocus={onCloseAutoFocus}
      >
        <SheetHeader className="flex flex-row items-center justify-between p-4 px-5 space-y-0">
          <SheetTitle className="text-section font-medium">
            {getActionLabel(log)} {getTargetLabel(log)?.toLowerCase()}
          </SheetTitle>
          <Button variant="ghost" size="icon-sm" onClick={() => onOpenChange(false)}>
            <X className="size-4" />
            <span className="sr-only">Close</span>
          </Button>
        </SheetHeader>

        <Separator />
        <ScrollArea fade="mask" className="flex-1 min-h-0">
          <div className="flex flex-col px-5 py-4 gap-3">
            <Field label="Time">{new Date(log.createdAt).toLocaleString(timestampLocale)}</Field>
            <Field label="Actor">{log.actorEmail || log.actorId}</Field>
            {log.source && <Field label="Source">{log.source}</Field>}
            {log.ipAddress && <Field label="IP address">{log.ipAddress}</Field>}
            {log.userAgent && <Field label="User agent">{log.userAgent}</Field>}
            {log.targetType && <Field label="Target">{getTargetLabel(log)}</Field>}
            {log.targetId && (
              <Field label={targetIdentifierLabel}>
                <CopyableValue value={log.targetId} label={targetIdentifierCopyLabel} />
              </Field>
            )}
            <Field label="Result">
              <ResultLabel log={log} />
            </Field>
            {log.errorMessage && <Field label="Error">{log.errorMessage}</Field>}
            <Field label="Event ID">
              <CopyableValue value={log.id} label="event ID" />
            </Field>
          </div>

          {details.length > 0 && (
            <>
              <Separator />
              <div className="flex flex-col px-5 py-4 gap-3">
                <span className="text-em font-medium">Details</span>
                {details.map(([label, value]) => (
                  <Field key={label} label={label}>
                    {value}
                  </Field>
                ))}
              </div>
            </>
          )}
        </ScrollArea>
      </SheetContent>
    </Sheet>
  )
}
