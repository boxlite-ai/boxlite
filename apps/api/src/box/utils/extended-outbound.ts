import type { Job } from '../entities/job.entity'
import type { Runner } from '../entities/runner.entity'

export const EXTENDED_OUTBOUND = 'extended-outbound'

type NetworkFields = {
  outboundEnabled?: boolean
  outboundAllowNet?: string[] | null
  outboundDenyNet?: string[] | null
}

// A missing marker preserves the original interpretation of historical allows.
export function storedDenies(allow?: string[] | null, deny?: string[] | null): string[] | null {
  if (deny?.length) return deny
  return allow?.some((rule) => rule.includes(':')) ? [] : null
}

export function requiresExtendedOutbound(box: NetworkFields): boolean {
  return box.outboundDenyNet != null || (box.outboundAllowNet?.length ?? 0) > 10
}

export function extendedRequest(box: NetworkFields): boolean {
  return storedDenies(box.outboundAllowNet, box.outboundDenyNet) !== null || (box.outboundAllowNet?.length ?? 0) > 10
}

export function outboundJobFields(box: NetworkFields) {
  if (!requiresExtendedOutbound(box)) return {}
  return {
    outbound: {
      mode: box.outboundEnabled ? 'enabled' : 'disabled',
      allow_net: box.outboundAllowNet ?? [],
      ...(box.outboundDenyNet == null ? { unmarked: true } : { deny_net: box.outboundDenyNet }),
    },
  }
}

export function supportsExtendedOutbound(runner: Pick<Runner, 'apiVersion' | 'capabilities'>): boolean {
  return runner.apiVersion === '2' && !!runner.capabilities?.includes(EXTENDED_OUTBOUND)
}

export function hasExtendedOutbound(job: Pick<Job, 'payload'>): boolean {
  if (!job.payload) return false
  try {
    return JSON.parse(job.payload)?.outbound != null
  } catch {
    // Other job types may store plain text.
    return false
  }
}

// Only pass column expressions supplied by TypeORM or literal SQL here.
export function extendedOutboundSql(column: string): string {
  return `(CASE WHEN pg_input_is_valid(${column}, 'jsonb') THEN ${column}::jsonb ->> 'outbound' IS NOT NULL ELSE false END)`
}
