/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, Logger, RequestMethod } from '@nestjs/common'
import { GUARDS_METADATA, METHOD_METADATA, PATH_METADATA } from '@nestjs/common/constants'
import { DiscoveryService, MetadataScanner, Reflector } from '@nestjs/core'
import { MCP_STRATEGY, type McpStrategy } from '@rekog/mcp-nest'
import type { Request } from 'express'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../auth/runner-auth.guard'
import { INSUFFICIENT_BALANCE_CODE } from '../box/errors/insufficient-balance.error'
import { ProxyGuard } from '../box/guards/proxy.guard'
import { RequiredOrganizationResourcePermissions } from '../organization/decorators/required-organization-resource-permissions.decorator'
import { collectAttach } from './mcp-attach'
import { McpCatalog, type McpCatalogSources, type McpOperation } from './mcp-catalog'
import {
  McpArgumentError,
  McpDispatcher,
  McpResponseError,
  MCP_MAX_BINARY_BYTES,
  type McpRestResponse,
} from './mcp-dispatcher'
import { routeShape } from './mcp-routes'
import { PUBLIC_TUNNEL_OPERATIONS } from './mcp-oauth-policy'

type ToolResult = {
  content: { type: 'text'; text: string }[]
  structuredContent?: Record<string, unknown>
  isError?: boolean
}

/** `@ApiOperation` metadata key (`DECORATORS.API_OPERATION`, which @nestjs/swagger does not export). */
const API_OPERATION_METADATA = 'swagger/apiOperation'
const WAIT_DEFAULT_SECONDS = 60
const WAIT_MAX_SECONDS = 300

/**
 * MCP `ToolAnnotations`, all required: an omitted hint falls back to the schema's
 * destructive, non-idempotent, open-world default, so hosts would prompt on reads.
 */
type ToolHints = { readOnlyHint: boolean; destructiveHint: boolean; idempotentHint: boolean; openWorldHint: boolean }

const READ: Omit<ToolHints, 'openWorldHint'> = { readOnlyHint: true, destructiveHint: false, idempotentHint: true }
const WRITE = { readOnlyHint: false, openWorldHint: true } as const

/** The box operations exposed as their own tools, with descriptions and hints written for agents. */
const DIRECT_TOOLS: Record<string, { title: string; description: string; annotations: ToolHints }> = {
  createBox: {
    title: 'Create a Box',
    description:
      'Create a box: an isolated Linux micro-VM started from a container image. Returns its id and state. startExecution starts it automatically.',
    annotations: { ...WRITE, destructiveHint: false, idempotentHint: false },
  },
  listBoxes: {
    title: 'List Boxes',
    description: 'List the boxes in your organization with their id, name, image and state.',
    annotations: { ...READ, openWorldHint: false },
  },
  getBox: {
    title: 'Get a Box',
    description: 'Get one box by id or name: state, image, resources and network settings.',
    annotations: { ...READ, openWorldHint: false },
  },
  startBox: {
    title: 'Start a Box',
    description: 'Start a stopped box.',
    annotations: { ...WRITE, destructiveHint: false, idempotentHint: true },
  },
  stopBox: {
    title: 'Stop a Box',
    description: 'Stop a running box. Its disk is kept, and startBox resumes it.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: true },
  },
  removeBox: {
    title: 'Remove a Box',
    description: 'Delete a box and its disk. This cannot be undone.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: true },
  },
  startExecution: {
    title: 'Run a command',
    description:
      'Run a command in a box, starting the box if needed. With wait (the default) it returns stdout, stderr and exit_code; with wait=false it returns the execution_id to poll with getExecution.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: false },
  },
  getExecution: {
    title: 'Get command status',
    description: 'Get the status and exit code of an execution. Output comes from startExecution with wait.',
    annotations: { ...READ, openWorldHint: false },
  },
  uploadFiles: {
    title: 'Upload files',
    description: 'Upload files into a box as a base64-encoded tar archive in body_base64.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: true },
  },
  downloadFiles: {
    title: 'Download files',
    description: 'Download a path from a box as a base64-encoded tar archive.',
    annotations: { ...READ, openWorldHint: true },
  },
  updateInboundNetwork: {
    title: 'Enable Box inbound access',
    description:
      'Enable inbound only with permission on a running or auto-resumable Box. This can restore other public ports and bound domains. Skip if already enabled. Do not retry uncertain writes.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: true },
  },
  prepareTunnel: {
    title: 'Publish a Box port',
    description:
      'Make a guest port public at its regional URL. Confirm public intent and enabled inbound first. Access can outlive the grant. An error may follow publication. Do not retry automatically.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: false },
  },
  getTunnelUrl: {
    title: 'Look up a public Box URL',
    description:
      'Read the regional URL without publishing or waking the Box. A 404 can mean inbound is disabled. A URL does not confirm service health.',
    annotations: { ...READ, openWorldHint: false },
  },
  revokeTunnel: {
    title: 'Withdraw a public Box port',
    description:
      'Withdraw only public access for one guest port. Existing connections stay open. Use a fresh key per intent. A replay reports history. Do not retry an uncertain withdrawal automatically.',
    annotations: { ...WRITE, destructiveHint: true, idempotentHint: true },
  },
}

/** Only DIRECT_TOOLS are callable. The catalog also supplies schemas and internal attach operations. */
@Injectable()
export class McpTools {
  private readonly logger = new Logger(McpTools.name)
  private catalog?: McpCatalog
  /** operationId → the permissions its route declares (`RequiredOrganizationResourcePermissions`). */
  private readonly permissions = new Map<string, string[]>()

  constructor(
    @Inject(MCP_STRATEGY) private readonly strategy: McpStrategy,
    private readonly dispatcher: McpDispatcher,
    private readonly discovery: DiscoveryService,
    private readonly scanner: MetadataScanner,
    private readonly reflector: Reflector,
  ) {}

  /** The permissions the route of a catalog operation declares; empty when it needs only membership. */
  requiredPermissions(operationId: string): string[] {
    return this.permissions.get(operationId) ?? []
  }

  /** Builds the catalog once the app is initialized (so its routes are registered) and registers the tools. */
  register(sources: Omit<McpCatalogSources, 'delegable'>): McpCatalog {
    const delegable = this.delegableOperationIds()
    const catalog = new McpCatalog({ ...sources, delegable: (id) => delegable.has(id) })
    this.catalog = catalog
    const routes = this.routePermissions()
    for (const op of catalog.all()) {
      const shape = routeShape(op.path)
      // An `@All` route serves every verb, so it decides any operation on its path.
      this.permissions.set(op.operationId, routes.get(`${op.method} ${shape}`) ?? routes.get(`all ${shape}`) ?? [])
    }
    for (const [operationId, { title, description, annotations }] of Object.entries(DIRECT_TOOLS)) {
      const op = catalog.get(operationId)
      if (!op) {
        throw new Error(`MCP direct tool ${operationId} is missing from the OpenAPI catalog`)
      }
      this.strategy.registerTool({
        name: operationId,
        title,
        description,
        annotations,
        parameters: toolParameters(op),
        handler: (args, _ctx, request: Request) => this.invoke(op, args, request),
      })
    }
    this.logger.log(`MCP catalog: ${catalog.all().length} operations`)
    return catalog
  }

  private async invoke(op: McpOperation, args: Record<string, unknown>, request: Request): Promise<ToolResult> {
    try {
      const { wait, wait_timeout_seconds, ...rest } = args
      const response = await this.dispatcher.call(op, rest, request)
      if (op.operationId === 'startExecution' && wait !== false && response.status < 300) {
        const executionId = (response.json as { execution_id?: string })?.execution_id
        if (executionId) {
          return await this.attach(String(rest.box_id), executionId, { wait_timeout_seconds }, request)
        }
      }
      return restResult(response)
    } catch (error) {
      if (error instanceof McpArgumentError || error instanceof McpResponseError) return errorResult(error.message)
      throw error
    }
  }

  /** Reads an execution's output over its attach WebSocket, authenticated by a one-time ticket. */
  private async attach(boxId: string, executionId: string, args: Record<string, unknown>, request: Request) {
    const ticketOp = this.catalog?.get('createAttachTicket')
    if (!ticketOp) return errorResult('Attach tickets are unavailable')
    const ticket = await this.dispatcher.call(ticketOp, { boxIdOrName: boxId, body: { executionId } }, request)
    const value = (ticket.json as { ticket?: string })?.ticket
    if (ticket.status >= 300 || !value) return restResult(ticket)
    // Over the dispatcher's private socket, so no TLS name or port is involved.
    const url = await this.dispatcher.webSocketUrl(
      `/api/v1/boxes/${encodeURIComponent(boxId)}` +
        `/executions/${encodeURIComponent(executionId)}/attach?stdin=0&ticket=${encodeURIComponent(value)}`,
    )
    const seconds = Math.min(Number(args.wait_timeout_seconds) || WAIT_DEFAULT_SECONDS, WAIT_MAX_SECONDS)
    const result = await collectAttach(url, executionId, seconds * 1000)
    if (result.code === INSUFFICIENT_BALANCE_CODE)
      return jsonResult({ code: result.code, message: result.message }, true)
    if (result.error) {
      // The socket closed without an exit frame, as it can when the process ended
      // before the attach: the execution's status still has the exit code.
      const statusOp = this.catalog?.get('getExecution')
      const status =
        statusOp && (await this.dispatcher.call(statusOp, { box_id: boxId, exec_id: executionId }, request))
      if (status?.status === 403) {
        const refusal = restResult(status)
        if (refusal.structuredContent?.code === INSUFFICIENT_BALANCE_CODE) return refusal
      }
      const info = status?.json as { status?: string; exit_code?: number | null } | undefined
      if (info?.status && info.status !== 'running') {
        return jsonResult({ ...result, error: undefined, complete: true, exit_code: info.exit_code ?? null })
      }
      return { ...jsonResult(result as unknown as Record<string, unknown>), isError: true }
    }
    return jsonResult(result as unknown as Record<string, unknown>)
  }

  /** `method /api/path` of every controller route → the permissions it declares. */
  private routePermissions(): Map<string, string[]> {
    const routes = new Map<string, string[]>()
    for (const wrapper of this.discovery.getControllers()) {
      const controller = wrapper.metatype as (new (...args: unknown[]) => unknown) | undefined
      if (!controller || !wrapper.instance) continue
      const prototype = Object.getPrototypeOf(wrapper.instance)
      for (const method of this.scanner.getAllMethodNames(prototype)) {
        const handler = prototype[method]
        const verb = Reflect.getMetadata(METHOD_METADATA, handler) as RequestMethod | undefined
        if (verb === undefined) continue
        const permissions =
          this.reflector.get(RequiredOrganizationResourcePermissions, handler) ??
          this.reflector.get(RequiredOrganizationResourcePermissions, controller) ??
          []
        for (const base of [Reflect.getMetadata(PATH_METADATA, controller) ?? ''].flat()) {
          for (const path of [Reflect.getMetadata(PATH_METADATA, handler) ?? ''].flat()) {
            routes.set(`${RequestMethod[verb].toLowerCase()} ${routeShape(`api/${base}/${path}`)}`, permissions)
          }
        }
      }
    }
    return routes
  }

  /**
   * Dashboard `operationId`s a delegated caller can run: routes behind
   * `CombinedAuthGuard` that no runner or proxy guard also requires. JWT-only,
   * anonymous and machine routes are left out.
   */
  private delegableOperationIds(): Set<string> {
    const ids = new Set<string>()
    for (const wrapper of this.discovery.getControllers()) {
      const controller = wrapper.metatype as (new (...args: unknown[]) => unknown) | undefined
      if (!controller || !wrapper.instance) continue
      const classGuards = Reflect.getMetadata(GUARDS_METADATA, controller) ?? []
      const prototype = Object.getPrototypeOf(wrapper.instance)
      for (const method of this.scanner.getAllMethodNames(prototype)) {
        const handler = prototype[method]
        const guards: unknown[] = [...classGuards, ...(Reflect.getMetadata(GUARDS_METADATA, handler) ?? [])]
        const has = (guard: unknown) => guards.some((g) => g === guard || (g as object)?.constructor === guard)
        if (has(CombinedAuthGuard) && !has(RunnerAuthGuard) && !has(ProxyGuard)) {
          const explicit = Reflect.getMetadata(API_OPERATION_METADATA, handler)?.operationId
          ids.add(explicit ?? `${controller.name}_${method}`)
        }
      }
    }
    return ids
  }
}

function toolParameters({ operationId, inputSchema: schema }: McpOperation): Record<string, unknown> {
  if (operationId === 'startExecution') return withWait(schema)
  if (!PUBLIC_TUNNEL_OPERATIONS.has(operationId)) return schema
  const properties: Record<string, unknown> = {
    ...(schema.properties as Record<string, unknown>),
    box_id: { type: 'string', minLength: 1, description: 'Exact Box ID returned by getBox' },
  }
  const required = new Set(schema.required as string[])
  if (operationId === 'updateInboundNetwork' || operationId === 'prepareTunnel') {
    const enable = operationId === 'updateInboundNetwork'
    required.add('body')
    properties.body = {
      type: 'object',
      properties: enable
        ? { mode: { type: 'string', const: 'enabled' } }
        : { isPublic: { type: 'boolean', const: true } },
      required: [enable ? 'mode' : 'isPublic'],
      additionalProperties: false,
    }
  }
  return { ...schema, properties, required: [...required] }
}

function withWait(schema: Record<string, unknown>): Record<string, unknown> {
  const properties = (schema.properties ?? {}) as Record<string, unknown>
  return {
    ...schema,
    properties: {
      ...properties,
      wait: { type: 'boolean', default: true, description: 'Wait for the command to exit and return its output' },
      wait_timeout_seconds: {
        type: 'integer',
        minimum: 1,
        maximum: WAIT_MAX_SECONDS,
        default: WAIT_DEFAULT_SECONDS,
        description: 'How long to wait; on timeout the result has complete=false and partial output',
      },
    },
  }
}

function restResult(response: McpRestResponse): ToolResult {
  const isError = response.status >= 400
  if (response.json !== undefined) {
    const structured: Record<string, unknown> =
      response.json && typeof response.json === 'object' && !Array.isArray(response.json)
        ? (response.json as Record<string, unknown>)
        : { items: response.json }
    const nested = structured.error as { code?: string; message?: string } | undefined
    const reason = isError && nested?.code === INSUFFICIENT_BALANCE_CODE ? { ...structured, ...nested } : structured
    return { content: [{ type: 'text', text: JSON.stringify(response.json) }], structuredContent: reason, isError }
  }
  if (response.body.length === 0) {
    return { content: [{ type: 'text', text: `HTTP ${response.status}` }], isError }
  }
  if (/^text\//.test(response.contentType)) {
    return { content: [{ type: 'text', text: response.body.toString('utf8') }], isError }
  }
  if (response.body.length > MCP_MAX_BINARY_BYTES) {
    return errorResult(`Response of ${response.body.length} bytes exceeds the ${MCP_MAX_BINARY_BYTES}-byte limit`)
  }
  return jsonResult({ content_type: response.contentType, base64: response.body.toString('base64') }, isError)
}

function jsonResult(value: Record<string, unknown>, isError = false): ToolResult {
  return { content: [{ type: 'text', text: JSON.stringify(value) }], structuredContent: value, isError }
}

function errorResult(message: string): ToolResult {
  return { content: [{ type: 'text', text: message }], isError: true }
}
