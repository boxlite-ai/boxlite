/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { applyDecorators, Get, Post } from '@nestjs/common'
import { RequireFlagsEnabled } from '@openfeature/nestjs-sdk'
import type { NextFunction, Request, Response } from 'express'
import { createProxyMiddleware, fixRequestBody } from 'http-proxy-middleware'
import { Audit } from '../audit/decorators/audit.decorator'
import { AuditAction } from '../audit/enums/audit-action.enum'
import { AuditTarget } from '../audit/enums/audit-target.enum'
import { FeatureFlags } from '../common/constants/feature-flags'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { OrganizationResourcePermission } from '../organization/enums/organization-resource-permission.enum'

export function AgentRoute(suffix: string, action?: AuditAction) {
  const path = `:boxId/agents${suffix}`
  return applyDecorators(
    action ? Post(path) : Get(path),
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
  target: string
  path: string
  apiKey: string
}

const runner = Symbol('agent runner')

export function createAgentProxy() {
  const proxy = createProxyMiddleware<Request & { [runner]: AgentRunner }, Response>({
    router(req, _res, options) {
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
        // The body parser consumed JSON. fixRequestBody writes it with a Content-Length.
        if (req.body !== undefined && req.is(['application/json', 'application/*+json']))
          upstream.removeHeader('transfer-encoding')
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
          req.method === 'POST' ? 'Runner unavailable; operation outcome is unknown' : 'Runner unavailable'
        res
          .status(503)
          .json({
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
