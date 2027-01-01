/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { z } from 'zod'

/** Spec-first /v1/domains contract, outside the generated Nest client. */
export interface HeldDomain {
  hostname: string
  url: string
  target: { type: 'box'; box: string; port: number } | { type: 'app'; app: string; environment?: string } | null
}

const domainQuota = z.object({ limit: z.number(), used: z.number(), remaining: z.number() })
type DomainQuota = z.infer<typeof domainQuota>

export interface DomainList extends DomainQuota {
  domains: (HeldDomain & { kind: 'platform' | 'custom' })[]
  min_length: number
  domain_suffix: string | null
}

const customDomain = z.object({
  id: z.string().min(1),
  hostname: z.string().min(1),
  phase: z.enum(['pending_verification', 'pending_certificate_dns', 'provisioning', 'ready', 'superseded']),
  confirmed: z.boolean(),
  submissionStatus: z.enum(['not_submitted', 'unknown', 'accepted']),
  progress: z.enum(['preparing_dns', 'awaiting_dns', 'certificate_pending', 'mapping_pending', 'tls_pending', 'ready']),
  retryAfter: z.number(),
  dnsChecks: z.array(
    z.object({
      record: z.enum(['ownership', 'traffic', 'certificate']),
      status: z.enum(['passed', 'failed', 'unavailable']),
      errorCode: z.string().optional(),
    }),
  ),
  certificateState: z.string().optional(),
  certificateExpiresAt: z.string().nullish(),
  certificateObservedAt: z.string().nullish(),
  tlsCheckedAt: z.string().nullish(),
  ready: z.boolean(),
  errorCode: z.string().nullable(),
  challengeExpiresAt: z.string().nullable(),
  dnsRecords: z.array(z.object({ name: z.string(), type: z.enum(['CNAME', 'TXT']), value: z.string() })),
})

export const customDomainList = domainQuota.extend({
  enabled: z.boolean(),
  subscription: z.enum(['active', 'required', 'unavailable']),
  domains: z.array(customDomain),
})

export type CustomDomain = z.infer<typeof customDomain>
export type CustomDomainList = z.infer<typeof customDomainList>

export class UnconfirmedDomainUpdate extends Error {}

export function readCustomDomainUpdate(value: unknown): CustomDomain {
  const result = customDomain.safeParse(value)
  if (!result.success) throw new UnconfirmedDomainUpdate('Could not confirm the domain update.')
  return result.data
}
