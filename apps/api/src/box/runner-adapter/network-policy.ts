import { HttpException, ServiceUnavailableException } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'

export type OutboundPolicy = { mode: 'enabled' | 'disabled'; allow_net: string[] }

export type ProxyPolicy = OutboundPolicy & { udp?: 'blocked' | 'proxy' }

// Runtime control needs an acknowledgement; lifecycle jobs cannot provide one.
export async function setRunnerOutbound(
  runner: Runner,
  boxId: string,
  policy: OutboundPolicy,
  updatedAtMs?: number,
): Promise<void> {
  const endpoint = runner.apiUrl || runner.proxyUrl
  if (!endpoint) throw new ServiceUnavailableException('Runner has no control endpoint')
  const headers: Record<string, string> = {
    Authorization: `Bearer ${runner.apiKey}`,
    'Content-Type': 'application/json',
  }
  if (runner.apiVersion === '2' && updatedAtMs !== undefined) {
    if (!Number.isSafeInteger(updatedAtMs) || updatedAtMs <= 0) {
      throw new ServiceUnavailableException('Box update timestamp is unavailable')
    }
    headers['X-Boxlite-Box-Updated-At-Ms'] = String(updatedAtMs)
  }
  let response: Response
  try {
    response = await fetch(`${endpoint.replace(/\/$/, '')}/v1/boxes/${encodeURIComponent(boxId)}/network/outbound`, {
      method: 'PUT',
      headers,
      body: JSON.stringify(policy),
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
