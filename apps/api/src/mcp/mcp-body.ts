/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  BadRequestException,
  type CanActivate,
  type ExecutionContext,
  HttpException,
  type INestApplication,
  type RawBodyRequest,
  Injectable,
} from '@nestjs/common'
import { json, type NextFunction, type Request, type RequestHandler, type Response, urlencoded } from 'express'
import { decode } from 'iconv-lite'
import { isAgentApiPath } from '../boxlite-rest/agent-path'
import { isFileUploadRoute } from '../boxlite-rest/file-upload-http'
import { isBoxPolicyWrite, parseBoxWrite } from '../boxlite-rest/box-write-json'
import { isProxyCredentialWrite, parseProxyCredentialWrite } from '../box/outbound-proxy/proxy-registry-body'
import { hasDuplicateMembers } from '../common/utils/json-members'
import { MCP_ROUTE } from './mcp-auth-metadata'

/**
 * JSON limit for `/mcp`: a tool call carries up to 8 MiB of binary as base64
 * (11,184,812 bytes) plus its JSON-RPC envelope. Other routes keep the 100 KB default.
 */
export const MCP_JSON_LIMIT_BYTES = 12 * 1024 * 1024

/** {@link MCP_ROUTE}, matched as Express routes it: any case, with or without a trailing slash. */
const MCP_PATH = new RegExp(`^${MCP_ROUTE}/?$`, 'i')
const CLOUD_APP_PATH = /^\/api\/(?:internal\/apps\/ingress\/|v1\/[^/]+\/apps(?:\/|$))/i
const AGENT_MODEL_PATH = /^\/api\/agent-model\//i
const POSTHOG_RELAY_PATH = /^(?:\/api\/analytics\/organizations\/[^/]+\/posthog|\/ingest)\//i

/**
 * The API's body parsers, for an app created with `bodyParser: false`: the
 * defaults Nest would register (JSON, and extended form bodies), except on
 * `/mcp`, whose body {@link McpBodyGuard} reads once the caller is
 * authenticated, and Cloud App, agent model, PostHog relay and `/ingest` routes, whose handlers consume
 * the original upload, webhook, model request, visitor or analytics stream. Call before `app.init()`.
 */
export function useApiBodyParsers(app: INestApplication): void {
  app.use((req: Request, res: Response, next: NextFunction) =>
    isProxyCredentialWrite(req.method, req.path) ? parseProxyCredentialWrite(req, res, next) : next(),
  )
  const parseJson = json()
  const parseAgentJson = json({
    verify(req: RawBodyRequest<Request>, _res, body, charset) {
      // Match Express charset and BOM handling while preserving the JSON text the runner validates.
      req.rawBody = Buffer.from(decode(body, charset))
    },
  })
  const jsonByRoute: RequestHandler = (req, res, next) => {
    if (isBoxPolicyWrite(req.method, req.path)) return parseBoxWrite(req, res, next)
    return (isAgentApiPath(req.path) ? parseAgentJson : parseJson)(req, res, next)
  }
  for (const parse of [jsonByRoute, urlencoded({ extended: true })]) {
    app.use((req: Request, res: Response, next: NextFunction) =>
      isProxyCredentialWrite(req.method, req.path) ||
      MCP_PATH.test(req.path) ||
      CLOUD_APP_PATH.test(req.path) ||
      POSTHOG_RELAY_PATH.test(req.path) ||
      AGENT_MODEL_PATH.test(req.path) ||
      (req.method === 'PATCH' && isFileUploadRoute(req.path))
        ? next()
        : parse(req, res, next),
    )
  }
}

/**
 * Reads the `/mcp` JSON body after `McpAuthGuard`, so an unauthenticated
 * caller gets its counted 401 before any byte of the body is buffered or parsed.
 * Parse errors keep the statuses the global parsers give them: invalid JSON is
 * the 400 `BodyParserErrorModule` sends, and 413 or 415 stay as they are.
 */
@Injectable()
export class McpBodyGuard implements CanActivate {
  private readonly parse: RequestHandler = json({
    limit: MCP_JSON_LIMIT_BYTES,
    verify(_req, _res, buffer, charset) {
      // A checkpoint can inherit a proxy even when the call contains no network fields.
      let call = false
      let boxWrite = false
      const duplicate = hasDuplicateMembers(decode(buffer, charset), (path, name, read) => {
        if (path.length === 1 && name === 'method') call ||= read() === 'tools/call'
        if (path.length === 2 && path[1] === 'params' && name === 'name') {
          const tool = read()
          boxWrite ||= tool === 'createBox' || tool === 'updateOutboundNetwork'
        }
      })
      if (duplicate && call && boxWrite) throw new SyntaxError('Duplicate JSON member')
    },
  })

  async canActivate(context: ExecutionContext): Promise<boolean> {
    const http = context.switchToHttp()
    await new Promise<void>((resolve, reject) =>
      // A body already read is skipped by the parser, so a second pass is a no-op.
      this.parse(http.getRequest<Request>(), http.getResponse<Response>(), (error?: unknown) =>
        error ? reject(httpError(error)) : resolve(),
      ),
    )
    return true
  }
}

function httpError(error: unknown): unknown {
  if (
    (error as { type?: string })?.type === 'entity.verify.failed' ||
    (error instanceof SyntaxError && 'body' in error)
  )
    return new BadRequestException('Invalid JSON in request body')
  const status = (error as { status?: unknown }).status
  if (typeof status === 'number' && status >= 400 && status < 500) {
    return new HttpException((error as Error).message, status)
  }
  return error
}
