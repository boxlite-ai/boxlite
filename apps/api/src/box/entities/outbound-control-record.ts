import type { OutboundSnapshot } from '../runner-adapter/outbound-control'

/** Private durable intent; the full candidate survives loss of its coordinator. */
export type OutboundPending = {
  expected: string
  candidate: OutboundSnapshot
  runnerId: string
  bootId?: string
}

export type OutboundControlRecord = {
  version: 1
  revision: string
  pending?: OutboundPending
  earlier?: OutboundPending[]
  handoffRunnerId?: string
}

export const MAX_OUTBOUND_ATTEMPTS = 16

export function outboundAttempts(control: OutboundControlRecord): OutboundPending[] {
  return control.pending ? [...(control.earlier ?? []), control.pending] : []
}
