/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { Controller, Get, NotFoundException, Param, Post, Req, Res } from '@nestjs/common'
import { ApiExcludeController } from '@nestjs/swagger'
import type { Request, Response } from 'express'
import { TypedConfigService } from '../config/typed-config.service'
import { forward, posthogUpstream, query, relayBodyLimitBytes, relayTimeoutMs } from './posthog-relay.controller'

const capturePaths = ['e', 'i/v0/e', 'batch'] as const

/** Routes served outside the `/api` prefix, on the Console's own origin. */
export const POSTHOG_PROXY_ROUTES = [
  ...capturePaths.map((path) => `ingest/${path}`),
  'ingest/flags',
  'ingest/array/:token/config',
]

/**
 * A first-party path for the Console's posthog-js, so ad blockers that drop the PostHog host
 * cannot drop `$identify`. `ingest` is PostHog's documented example name; its proxy docs advise
 * against names such as `ph` or `posthog`, which blockers match.
 * Unauthenticated: the browser opts out for a saved "off" before
 * sending. Only the listed paths reach the configured host, with the body and content type
 * alone: no cookies, credentials or client address. Recordings keep the authenticated relay.
 */
@ApiExcludeController()
@Controller('ingest')
export class PostHogProxyController {
  private readonly host?: string
  private readonly token?: string

  constructor(config: TypedConfigService) {
    this.token = config.get('posthog.apiKey')
    this.host = this.token ? config.get('posthog.host') : undefined
  }

  @Post([...capturePaths, 'flags'])
  async capture(@Req() req: Request, @Res() res: Response) {
    const host = this.requireHost()
    if (Number(req.headers['content-length']) > relayBodyLimitBytes) {
      req.resume()
      return res.status(413).end()
    }
    const path = req.path.replace(/^\/ingest\//i, '').replace(/\/$/, '')
    const upstream = await forward(req, `${posthogUpstream(host, 'api')}/${path}/${query(req)}`)
    // posthog-js backs off on a 429 by this header.
    if (upstream.retryAfter) res.setHeader('Retry-After', upstream.retryAfter)
    res.status(upstream.status).type(upstream.type).send(upstream.body)
  }

  @Get('array/:token/config')
  async remoteConfig(@Param('token') token: string, @Req() req: Request, @Res() res: Response) {
    const host = this.requireHost()
    if (token !== this.token) throw new NotFoundException()
    const upstream = await fetch(
      `${posthogUpstream(host, 'assets')}/array/${encodeURIComponent(token)}/config${query(req)}`,
      { signal: AbortSignal.timeout(relayTimeoutMs) },
    ).catch(() => undefined)
    if (!upstream) return res.status(502).end()
    res.status(upstream.status).type(upstream.headers.get('content-type') ?? 'application/json')
    res.send(Buffer.from(await upstream.arrayBuffer()))
  }

  private requireHost(): string {
    if (!this.host) throw new NotFoundException()
    return this.host
  }
}
