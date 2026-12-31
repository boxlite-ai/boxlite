import { HttpException, ServiceUnavailableException } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'
import { BadRequestError } from '../../exceptions/bad-request.exception'

export type OutboundPolicy = { mode: 'enabled' | 'disabled'; allow_net: string[]; deny_net?: string[] }

function outboundBody(policy: OutboundPolicy): string {
  const nested =
    policy.deny_net !== undefined || policy.allow_net.length > 10 || policy.allow_net.some((rule) => rule.includes(':'))
  return JSON.stringify(nested ? { outbound: policy } : policy)
}

const OUTBOUND_BODY_LIMIT = 64 * 1024

export function canReplayOutbound(policy: OutboundPolicy): boolean {
  if (Buffer.byteLength(outboundBody(policy)) > OUTBOUND_BODY_LIMIT) return false
  // Runtime reserves a clear even when the Runner request omits the denial list.
  return (
    policy.deny_net !== undefined ||
    Buffer.byteLength(JSON.stringify({ ...policy, deny_net: [] })) <= OUTBOUND_BODY_LIMIT
  )
}

// Replaying a saved policy after adding the first denial needs an explicit clear.
export function assertOutboundFits(policy: OutboundPolicy): void {
  if (Buffer.byteLength(outboundBody({ ...policy, deny_net: policy.deny_net ?? [] })) > OUTBOUND_BODY_LIMIT) {
    throw new BadRequestError('Outbound policy is too large')
  }
}

// Runtime control needs an acknowledgement; lifecycle jobs cannot provide one.
export async function setRunnerOutbound(runner: Runner, boxId: string, policy: OutboundPolicy): Promise<void> {
  const endpoint = runner.apiUrl || runner.proxyUrl
  if (!endpoint) throw new ServiceUnavailableException('Runner has no control endpoint')
  let response: Response
  try {
    response = await fetch(`${endpoint.replace(/\/$/, '')}/v1/boxes/${encodeURIComponent(boxId)}/network/outbound`, {
      method: 'PUT',
      headers: { Authorization: `Bearer ${runner.apiKey}`, 'Content-Type': 'application/json' },
      body: outboundBody(policy),
      signal: AbortSignal.timeout(10000),
    })
  } catch {
    throw new ServiceUnavailableException('Outbound update was not acknowledged; retry the complete policy')
  }
  if (response.ok) return
  const body = await response.json().catch(() => null)
  if ([404, 405, 501].includes(response.status) && !body?.error?.code) {
    throw new HttpException({ message: 'Runner does not support outbound policy updates', code: 'unsupported' }, 400)
  }
  throw new HttpException(
    {
      message: body?.error?.message || 'Runner rejected outbound policy',
      code: body?.error?.code || 'upstream_unavailable',
    },
    response.status,
  )
}
