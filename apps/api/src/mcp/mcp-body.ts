/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  type CanActivate,
  type ExecutionContext,
  HttpException,
  type INestApplication,
  Injectable,
} from '@nestjs/common'
import { json, type NextFunction, type Request, type RequestHandler, type Response, urlencoded } from 'express'
import { bodyParserException } from '../common/modules/body-parser-error.module'
import { MCP_ROUTE } from './mcp-auth-metadata'

/**
 * JSON limit for `/mcp`: a tool call carries up to 8 MiB of binary as base64
 * (11,184,812 bytes) plus its JSON-RPC envelope. Other routes keep the 100 KB default.
 */
export const MCP_JSON_LIMIT_BYTES = 12 * 1024 * 1024

/** {@link MCP_ROUTE}, matched as Express routes it: any case, with or without a trailing slash. */
const MCP_PATH = new RegExp(`^${MCP_ROUTE}/?$`, 'i')
const CLOUD_APP_PATH = /^\/api\/(?:internal\/apps\/ingress\/|v1\/[^/]+\/apps(?:\/|$))/i

/**
 * The API's body parsers, for an app created with `bodyParser: false`: the
 * defaults Nest would register (JSON, and extended form bodies), except on
 * `/mcp`, whose body {@link McpBodyGuard} reads once the caller is
 * authenticated, and Cloud App routes, whose handlers consume the original
 * upload, webhook or visitor stream. Call before `app.init()`.
 */
export function useApiBodyParsers(app: INestApplication): void {
  for (const parse of [json(), urlencoded({ extended: true })]) {
    app.use((req: Request, res: Response, next: NextFunction) =>
      MCP_PATH.test(req.path) || CLOUD_APP_PATH.test(req.path) ? next() : parse(req, res, next),
    )
  }
}

/**
 * Reads the `/mcp` JSON body after `McpAuthGuard`, so an unauthenticated
 * caller gets its counted 401 before any byte of the body is buffered or parsed.
 * Parse errors use the same status and code as the API's default parsers.
 */
@Injectable()
export class McpBodyGuard implements CanActivate {
  private readonly parse: RequestHandler = json({ limit: MCP_JSON_LIMIT_BYTES })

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
  const exception = bodyParserException(error)
  if (exception) return exception
  const status = error instanceof Error && 'status' in error ? error.status : undefined
  if (error instanceof Error && typeof status === 'number' && status >= 400 && status < 500) {
    return new HttpException(error.message, status)
  }
  return error
}
