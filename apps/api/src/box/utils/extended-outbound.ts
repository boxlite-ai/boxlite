import { nativeIPv6Rule } from './network-validation.util'
import { JobType } from '../enums/job-type.enum'
import type { Job } from '../entities/job.entity'
import type { Runner } from '../entities/runner.entity'

export const EXTENDED_OUTBOUND = 'extended-outbound'

export const DUAL_STACK = 'extended_dual_stack'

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

export function needsIPv6(box: NetworkFields): boolean {
  return !!(box.outboundAllowNet?.some(nativeIPv6Rule) || box.outboundDenyNet?.some(nativeIPv6Rule))
}

export function placement(box: NetworkFields): { requiresExtendedOutbound?: boolean; requiresNativeIPv6?: boolean } {
  if (!requiresExtendedOutbound(box)) return {}
  return { requiresExtendedOutbound: true, ...(needsIPv6(box) && { requiresNativeIPv6: true }) }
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

// Ordinary restore expectations must not opt a job into extended placement.
export function restoreOutboundFields(box: NetworkFields) {
  if (requiresExtendedOutbound(box)) return outboundJobFields(box)
  const enabled = box.outboundEnabled !== false
  return {
    ordinaryOutbound: {
      mode: enabled ? 'enabled' : 'disabled',
      allow_net: enabled ? (box.outboundAllowNet ?? []) : [],
    },
  }
}

export function supportsExtendedOutbound(
  runner: Pick<Runner, 'apiVersion' | 'capabilities'>,
  box?: NetworkFields,
): boolean {
  return (
    runner.apiVersion === '2' &&
    !!runner.capabilities?.includes(EXTENDED_OUTBOUND) &&
    (!box || !needsIPv6(box) || runner.capabilities.includes(DUAL_STACK))
  )
}

function jobOutbound(job: Pick<Job, 'payload'>) {
  if (!job.payload) return undefined
  try {
    return JSON.parse(job.payload)?.outbound
  } catch {
    // Other job types may store plain text.
    return undefined
  }
}

export function hasExtendedOutbound(job: Pick<Job, 'payload'>): boolean {
  return jobOutbound(job) != null
}

export function archiveSource(type: JobType): boolean {
  return type === JobType.EXPORT_BOX || type === JobType.EXPORT_CHECKPOINT || type === JobType.UPLOAD_CHECKPOINT
}

export function claimableOutbound(job: Pick<Job, 'payload' | 'type'>, capabilities: string[]): boolean {
  const policy = jobOutbound(job)
  if (policy == null) return true
  if (!capabilities.includes(EXTENDED_OUTBOUND) || typeof policy !== 'object' || Array.isArray(policy)) return false
  for (const rules of [policy.allow_net, policy.deny_net]) {
    if (rules != null && (!Array.isArray(rules) || rules.some((rule) => typeof rule !== 'string'))) return false
  }
  return (
    archiveSource(job.type) ||
    capabilities.includes(DUAL_STACK) ||
    !needsIPv6({ outboundAllowNet: policy.allow_net, outboundDenyNet: policy.deny_net })
  )
}

// Only pass column expressions supplied by TypeORM or literal SQL here.
export function extendedOutboundSql(column: string): string {
  return `(CASE WHEN pg_input_is_valid(${column}, 'jsonb') THEN ${column}::jsonb ->> 'outbound' IS NOT NULL ELSE false END)`
}
