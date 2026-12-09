/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import type { Agent } from 'node:http'
import { applyDecorators, Delete, Get, Post, type RawBodyRequest } from '@nestjs/common'
import { RequireFlagsEnabled } from '@openfeature/nestjs-sdk'
import type { NextFunction, Request, Response } from 'express'
import { createProxyMiddleware, fixRequestBody } from 'http-proxy-middleware'
import { Audit } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { FeatureFlags } from '../common/constants/feature-flags'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'

export function AgentRoute(route: typeof Get | typeof Post | typeof Delete, suffix: string, action?: AuditAction) {
  const path = `:boxId/agents${suffix}`
  return applyDecorators(
    route(path),
    RequiredOrganizationResourcePermissions([OrganizationResourcePermission.WRITE_BOXES]),
    RequireFlagsEnabled({ flags: [{ flagKey: FeatureFlags.AGENT_API, defaultValue: false }] }),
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
      proxyRes(upstream, _req, res) {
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
        const requestId = res.getHeader('X-Request-Id') ?? req.get('X-Request-Id')
        const message =
          req.method === 'POST' || req.method === 'DELETE'
            ? 'Runner unavailable; operation outcome is unknown'
            : 'Runner unavailable'
        res.status(503).json({
          error: { type: 'UpstreamUnavailableError', code: 'upstream_unavailable', message, request_id: requestId },
        })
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
