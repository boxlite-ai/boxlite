/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { Readable, Transform } from 'node:stream'
import { Controller, Get, NotFoundException, Param, ParseUUIDPipe, Post, Req, Res, UseGuards } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import { AuthGuard } from '@nestjs/passport'
import type { Request, Response } from 'express'
import { AuthContext } from '../common/decorators/auth-context.decorator'
import type { AuthContext as Principal } from '../common/interfaces/auth-context.interface'
import { TypedConfigService } from '../config/typed-config.service'
import { AnalyticsConsentService } from './services/analytics-consent.service'

/** posthog-js splits recording batches near 7 MB, so one request stays under this. */
export const relayBodyLimitBytes = 8 * 1024 * 1024
export const relayTimeoutMs = 10_000

/**
 * Where posthog-js would send a request for `host`: PostHog Cloud app hosts map to their
 * regional ingestion (`api`) or asset (`assets`) hosts; any other host is used as-is.
 */
export function posthogUpstream(host: string, target: 'api' | 'assets'): string {
  const base = host.trim().replace(/\/$/, '')
  const region = base.match(/^https:\/\/(us|eu)(?:-assets)?(?:\.i)?\.posthog\.com$/i)?.[1]?.toLowerCase()
  const cloud = region ?? (/^https:\/\/app\.posthog\.com$/i.test(base) ? 'us' : undefined)
  if (!cloud) return base
  return `https://${cloud}${target === 'assets' ? '-assets' : ''}.i.posthog.com`
}

/**
 * Checks the member and creator's recording preferences for snapshots and explicit
 * grants for exceptions. Only the body and its content type
 * leave the API: no cookies, credentials or client address.
 */
@ApiExcludeController()
@UseGuards(AuthGuard('jwt'))
@Controller('analytics/organizations/:organizationId/posthog')
export class PostHogRelayController {
  private readonly host?: string
  private readonly token?: string

  constructor(
    private readonly consent: AnalyticsConsentService,
    config: TypedConfigService,
  ) {
    this.token = config.get('posthog.apiKey')
    this.host = this.token ? config.get('posthog.host') : undefined
  }

  @Post('e')
  events(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) org: string,
    @Req() req: Request,
    @Res() res: Response,
  ) {
    return this.capture(actor, org, 'e', req, res)
  }

  @Post('s')
  recordings(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) org: string,
    @Req() req: Request,
    @Res() res: Response,
  ) {
    return this.capture(actor, org, 's', req, res)
  }

  /**
   * While recording, posthog-js sends every request to the relay, because its request headers
   * would otherwise carry the bearer token to PostHog. Flags stay available to every member.
   */
  @Post('flags')
  async flags(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) org: string,
    @Req() req: Request,
    @Res() res: Response,
  ) {
    const host = this.requireHost()
    await this.consent.requireMember(actor.userId, org)
    const upstream = await forward(req, `${posthogUpstream(host, 'api')}/flags/${query(req)}`)
    passRetryAfter(res, upstream)
    res.status(upstream.status).type(upstream.type).send(upstream.body)
  }

  /** posthog-js refreshes its remote config hourly from the same host. */
  @Get('array/:token/config')
  async remoteConfig(
    @AuthContext() actor: Principal,
    @Param('organizationId', ParseUUIDPipe) org: string,
    @Param('token') token: string,
    @Req() req: Request,
    @Res() res: Response,
  ) {
    const host = this.requireHost()
    if (token !== this.token) throw new NotFoundException()
    await this.consent.requireMember(actor.userId, org)
    const upstream = await fetch(
      `${posthogUpstream(host, 'assets')}/array/${encodeURIComponent(this.token ?? '')}/config${query(req)}`,
      {
        signal: AbortSignal.timeout(relayTimeoutMs),
      },
    ).catch(() => undefined)
    if (!upstream) return res.status(502).end()
    res.status(upstream.status).type(upstream.headers.get('content-type') ?? 'application/json')
    res.send(Buffer.from(await upstream.arrayBuffer()))
  }

  private async capture(actor: Principal, org: string, endpoint: 'e' | 's', req: Request, res: Response) {
    const host = this.requireHost()
    const send = async () => {
      const upstream = await forward(req, `${posthogUpstream(host, 'api')}/${endpoint}/${query(req)}`)
      passRetryAfter(res, upstream)
      res.status(upstream.status).end()
    }
    if (endpoint === 's') {
      const { recordingEnabled } = await this.consent.consolePreference(actor.userId, org)
      if (!recordingEnabled) return discard(req, res, 204)
    } else {
      await this.consent.requireMember(actor.userId, org)
    }
    if (Number(req.headers['content-length']) > relayBodyLimitBytes) return discard(req, res, 413)
    if (endpoint === 's') return send()
    const sent = await this.consent.dispatch(
      { users: [actor.userId], organizations: [org] },
      new Date(),
      send,
      undefined,
      'granted',
    )
    if (!sent) discard(req, res, 204)
  }

  private requireHost(): string {
    if (!this.host) throw new NotFoundException()
    return this.host
  }
}

/** posthog-js query parameters PostHog acts on, with the only values it sends. */
const forwardedParams: Record<string, string[]> = {
  compression: ['gzip-js', 'base64'],
  v: ['2'],
  only_evaluate_survey_feature_flags: ['true'],
}

/** Rebuilds the upstream query from known values; geolocation stays off, as the client address is never sent. */
export function query(req: Request): string {
  const params = new URLSearchParams({ ip: '0' })
  for (const [name, values] of Object.entries(forwardedParams)) {
    const value = values.find((known) => known === req.query[name])
    if (value) params.set(name, value)
  }
  return `?${params}`
}

function discard(req: Request, res: Response, status: number) {
  req.resume()
  res.status(status).end()
}

/** Returns PostHog's `Retry-After` to the browser; posthog-js backs off on a 429 by it. */
export function passRetryAfter(res: Response, upstream: { retryAfter?: string }) {
  if (upstream.retryAfter) res.setHeader('Retry-After', upstream.retryAfter)
}

/** Streams the request body upstream, stopping at {@link relayBodyLimitBytes}. */
export async function forward(
  req: Request,
  url: string,
): Promise<{ status: number; type: string; body: Buffer; retryAfter?: string }> {
  let size = 0
  const limited = new Transform({
    transform(chunk: Buffer, _encoding, done) {
      size += chunk.length
      done(size > relayBodyLimitBytes ? new Error('body too large') : null, chunk)
    },
  })
  const contentType = req.headers['content-type']
  try {
    const upstream = await fetch(url, {
      method: 'POST',
      headers: contentType ? { 'Content-Type': contentType } : {},
      body: Readable.toWeb(req.pipe(limited)) as ReadableStream,
      duplex: 'half',
      signal: AbortSignal.timeout(relayTimeoutMs),
    } as RequestInit)
    const type = upstream.headers.get('content-type') ?? 'application/json'
    const retryAfter = upstream.headers.get('retry-after') ?? undefined
    return { status: upstream.status, type, body: Buffer.from(await upstream.arrayBuffer()), retryAfter }
  } catch {
    req.unpipe(limited)
    req.resume()
    return { status: size > relayBodyLimitBytes ? 413 : 502, type: 'text/plain', body: Buffer.alloc(0) }
  }
}
