/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import type { Agent, IncomingMessage } from 'node:http'
import { applyDecorators, Get, Post, type RawBodyRequest } from '@nestjs/common'
import type { NextFunction, Request, Response } from 'express'
import { createProxyMiddleware, fixRequestBody } from 'http-proxy-middleware'
import { Audit } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'

export function AgentRoute(route: typeof Get | typeof Post, suffix: string, action?: AuditAction) {
  const path = `:boxId/agents${suffix}`
  return applyDecorators(
    route(path),
    RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES]),
    ...(action
      ? [
          Audit({
            action,
            targetType: AuditTarget.BOX,
            targetIdFromRequest: (req) => req.params.boxId,
            completion: 'response',
          }),
        ]
      : []),
  )
}

interface AgentRunner {
  agent: Agent
  target: string
  path: string
  apiKey: string
}

const runner = Symbol('agent runner')

function rewriteCreatedLocation(upstream: IncomingMessage, req: Request) {
  const location = upstream.headers.location
  if (req.method !== 'POST' || upstream.statusCode !== 201 || !location) return

  const member = /^\/v1\/boxes\/[^/]+\/agents\/(?:[^/]+\/turns\/)?([^/?#\\]+)$/.exec(location)?.[1]
  const collection = /\/(agents|turns)(\/?)$/i.exec(req.originalUrl.split('?', 1)[0])
  if (!member || !collection || /^(?:\.|%2e){1,2}$/i.test(member)) return

  // The requester resolves this reference under its own API prefix and Box path.
  upstream.headers.location = collection[2] ? './' + member : collection[1] + '/' + member
}

export function runnerUnavailable(req: Request, res: Response) {
  const requestId = res.getHeader('X-Request-Id') ?? req.get('X-Request-Id')
  const message = req.method === 'POST' ? 'Runner unavailable; operation outcome is unknown' : 'Runner unavailable'
  res.status(503).json({
    error: { type: 'UpstreamUnavailableError', code: 'upstream_unavailable', message, request_id: requestId },
  })
}

export function createAgentProxy() {
  const proxy = createProxyMiddleware<RawBodyRequest<Request> & { [runner]: AgentRunner }, Response>({
    router(req, _res, options) {
      options.agent = req[runner].agent
      options.headers = { authorization: `Bearer ${req[runner].apiKey}` }
      return req[runner].target
    },
    pathRewrite: (_path, req) => req[runner].path,
    changeOrigin: true,
    secure: false,
    proxyTimeout: 5 * 60 * 1000,
    on: {
      proxyReq(upstream, req, res) {
        if (res.destroyed) return upstream.destroy()
        if (req.rawBody) {
          // The JSON parser retained the validated source text as UTF-8.
          upstream.removeHeader('content-encoding')
          upstream.removeHeader('transfer-encoding')
          upstream.setHeader('content-type', 'application/json; charset=utf-8')
          upstream.setHeader('content-length', req.rawBody.length)
          upstream.write(req.rawBody)
          return
        }
        fixRequestBody(upstream, req)
      },
      proxyRes(upstream, req, res) {
        rewriteCreatedLocation(upstream, req)
        const mediaType = upstream.headers['content-type']?.split(';', 1)[0].trim().toLowerCase()
        if (mediaType !== 'text/event-stream') return
        // httpxy copies the upstream status and headers synchronously after this event.
        queueMicrotask(() => {
          if (!res.destroyed && !res.headersSent) res.flushHeaders()
        })
      },
      error(_error, req, res) {
        if (!('status' in res) || res.destroyed) return
        if (res.headersSent) {
          res.destroy()
          return
        }
        runnerUnavailable(req, res)
      },
    },
  })
  return (req: Request, res: Response, next: NextFunction, destination: AgentRunner) => {
    // Node already handled 100-continue. Forwarding Expect would suppress httpxy's proxyReq hook.
    delete req.headers.expect
    return proxy(Object.assign(req, { [runner]: destination }), res, (err) => {
      if (!res.headersSent && !res.destroyed) next(err)
    })
  }
}
