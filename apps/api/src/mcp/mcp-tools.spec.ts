/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Controller, Get, Post, UseGuards } from '@nestjs/common'
import { DiscoveryModule } from '@nestjs/core'
import { AuthGuard } from '@nestjs/passport'
import { ApiOperation, DocumentBuilder, SwaggerModule } from '@nestjs/swagger'
import { Test } from '@nestjs/testing'
import { MCP_STRATEGY } from '@rekog/mcp-nest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse } from 'yaml'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../auth/runner-auth.guard'
import { McpDispatcher } from './mcp-dispatcher'
import { servedOperations } from './mcp-routes'
import { McpTools } from './mcp-tools'
import { MCP_OAUTH_OPERATIONS, MCP_OAUTH_SCOPES } from './mcp-oauth-policy'

// `McpDispatcher` routes attach upgrades through `BoxliteWsProxyService`, whose
// proxy dependency ships ESM that Jest does not transform.
jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn(() => ({ upgrade: jest.fn() })) }))

@Controller('box')
@UseGuards(CombinedAuthGuard)
class DashboardBoxController {
  @Post(':boxIdOrName/attach-tickets')
  @ApiOperation({ operationId: 'createAttachTicket' })
  createAttachTicket() {}

  @Get(':boxIdOrName')
  @ApiOperation({ operationId: 'getBox' })
  getBox() {}
}

@Controller('jobs')
@UseGuards(CombinedAuthGuard, RunnerAuthGuard)
class RunnerJobController {
  @Get()
  @ApiOperation({ operationId: 'listJobs' })
  listJobs() {}
}

@Controller('organizations')
class OrganizationController {
  @Get()
  @UseGuards(AuthGuard('jwt'))
  @ApiOperation({ operationId: 'listOrganizations' })
  listOrganizations() {}
}

const spec = (name: string) => parse(readFileSync(resolve(__dirname, '../../../../openapi', name), 'utf8'))

type Tool = {
  name: string
  handler: (args: Record<string, unknown>, ctx?: unknown, request?: unknown) => Promise<unknown> | unknown
}

async function registered(served: Parameters<McpTools['register']>[0]['served'] = () => true) {
  const tools: Tool[] = []
  const dispatcher = { call: jest.fn().mockResolvedValue({ status: 200, json: { accepted: true } }) }
  const moduleRef = await Test.createTestingModule({
    imports: [DiscoveryModule],
    controllers: [DashboardBoxController, RunnerJobController, OrganizationController],
    providers: [
      McpTools,
      { provide: MCP_STRATEGY, useValue: { registerTool: (tool: Tool) => tools.push(tool) } },
      { provide: McpDispatcher, useValue: dispatcher },
    ],
  }).compile()
  const app = moduleRef.createNestApplication()
  app.setGlobalPrefix('api')
  await app.init()
  const dashboard = SwaggerModule.createDocument(app, new DocumentBuilder().build())
  const catalog = moduleRef
    .get(McpTools)
    .register({ box: spec('box.openapi.yaml'), admin: spec('admin.openapi.yaml'), dashboard, served })
  await app.close()
  return { tools, catalog, dispatcher }
}

describe('McpTools.register', () => {
  it('provides a display title and complete behavior hints on every registered tool', async () => {
    const { tools } = await registered()

    for (const tool of tools) {
      expect(tool).toEqual(
        expect.objectContaining({
          title: expect.any(String),
          annotations: expect.objectContaining({
            readOnlyHint: expect.any(Boolean),
            destructiveHint: expect.any(Boolean),
            idempotentHint: expect.any(Boolean),
            openWorldHint: expect.any(Boolean),
          }),
        }),
      )
    }
  })

  it('lists the direct box tools and four meta-tools, not one tool per operation', async () => {
    const { tools, catalog } = await registered()

    expect(tools.map((tool) => tool.name).sort()).toEqual(
      [
        'createBox',
        'downloadFiles',
        'getBox',
        'getExecution',
        'get_api_endpoint_schema',
        'read_api_endpoint',
        'write_api_endpoint',
        'listBoxes',
        'list_api_endpoints',
        'removeBox',
        'startBox',
        'startExecution',
        'stopBox',
        'uploadFiles',
      ].sort(),
    )
    expect(catalog.all().length).toBeGreaterThan(tools.length)
  })

  it.each([
    ['read_api_endpoint', 'getBox', 'removeBox'],
    ['write_api_endpoint', 'removeBox', 'getBox'],
  ])('%s dispatches only its operation class', async (name, allowed, denied) => {
    const { tools, dispatcher } = await registered()
    const tool = tools.find((candidate) => candidate.name === name) as Tool

    await tool.handler({ operationId: allowed, arguments: { box_id: 'b' } }, undefined, {})
    expect(dispatcher.call).toHaveBeenCalledTimes(1)
    dispatcher.call.mockClear()

    expect(tool.handler({ operationId: denied }, undefined, {})).toMatchObject({ isError: true })
    expect(dispatcher.call).not.toHaveBeenCalled()
    expect(tool.handler({ operationId: 'missing' })).toMatchObject({ isError: true })
  })

  it('identifies the invocation tool in discovered endpoint schemas', async () => {
    const { tools } = await registered()
    const schema = tools.find((tool) => tool.name === 'get_api_endpoint_schema') as Tool
    expect(schema.handler({ operationId: 'getBox' })).toMatchObject({
      structuredContent: { invocationTool: 'read_api_endpoint' },
    })
    expect(schema.handler({ operationId: 'removeBox' })).toMatchObject({
      structuredContent: { invocationTool: 'write_api_endpoint' },
    })
  })

  it('reaches delegable dashboard routes and leaves runner and JWT-only routes out', async () => {
    const { tools } = await registered()
    const list = tools.find((tool) => tool.name === 'list_api_endpoints') as Tool

    const result = (await list.handler({})) as {
      structuredContent: { endpoints: { operationId: string; path: string }[] }
    }
    const ids = result.structuredContent.endpoints.map((endpoint) => endpoint.operationId)

    expect(result.structuredContent.endpoints).toContainEqual(
      expect.objectContaining({ operationId: 'createAttachTicket', path: '/api/box/{boxIdOrName}/attach-tickets' }),
    )
    expect(ids).not.toContain('listJobs')
    expect(ids).not.toContain('listOrganizations')
  })

  it('keeps the v1 route when the dashboard reuses an operationId', async () => {
    const { catalog } = await registered()

    expect(catalog.get('getBox')).toMatchObject({ method: 'get', path: '/api/v1/boxes/{box_id}' })
  })

  it('maps tar and WebSocket operations to base64 bodies and the attach collector', async () => {
    const { catalog } = await registered()

    expect(catalog.get('uploadFiles')?.body).toMatchObject({ kind: 'binary', contentType: 'application/x-tar' })
    expect(catalog.get('uploadFiles')?.inputSchema).toMatchObject({
      properties: expect.objectContaining({ body_base64: expect.any(Object) }),
    })
    expect(catalog.get('attachExecution')?.webSocket).toBe(true)
    expect(catalog.get('startExecution')?.path).toBe('/api/v1/boxes/{box_id}/exec')
  })

  it('leaves out spec operations the served predicate rejects', async () => {
    const { catalog } = await registered((op) => !op.path.includes('/volumes'))

    expect(catalog.get('getBox')).toBeDefined()
    expect(catalog.get('listVolumes')).toBeUndefined()
  })

  it('exposes the five chunked upload operations via meta-tools without adding direct tools', async () => {
    const { tools, catalog } = await registered()
    const toolNames = tools.map((tool) => tool.name)
    const uploadOps = [
      ['createFileUpload', 'write_api_endpoint'],
      ['getFileUpload', 'read_api_endpoint'],
      ['appendFileUploadChunk', 'write_api_endpoint'],
      ['completeFileUpload', 'write_api_endpoint'],
      ['cancelFileUpload', 'write_api_endpoint'],
    ] as const
    const schema = tools.find((tool) => tool.name === 'get_api_endpoint_schema') as Tool

    for (const [operationId, invocationTool] of uploadOps) {
      expect(toolNames).not.toContain(operationId)
      expect(MCP_OAUTH_OPERATIONS.has(operationId)).toBe(true)
      const op = catalog.get(operationId)
      expect(op).toBeDefined()
      expect(op?.params.some((p) => p.name === 'Idempotency-Key')).toBe(false)
      expect(schema.handler({ operationId })).toMatchObject({
        structuredContent: { operationId, invocationTool },
      })
    }

    const append = catalog.get('appendFileUploadChunk')
    expect(append?.body).toEqual({ kind: 'binary', contentType: 'application/octet-stream', required: true })
    expect(append?.params).toContainEqual({ name: 'Upload-Offset', in: 'header', required: true })
    expect(append?.inputSchema).toMatchObject({
      properties: expect.objectContaining({
        'Upload-Offset': expect.any(Object),
        body_base64: expect.objectContaining({ contentEncoding: 'base64' }),
      }),
      required: expect.arrayContaining(['box_id', 'upload_id', 'Upload-Offset', 'body_base64']),
    })
  })

  it('maps 204 with Upload-Offset header to structured upload_offset and keeps plain 204 as HTTP 204', async () => {
    const { tools, dispatcher } = await registered()
    const write = tools.find((tool) => tool.name === 'write_api_endpoint') as Tool

    dispatcher.call.mockResolvedValueOnce({
      status: 204,
      contentType: '',
      headers: { 'upload-offset': '1048576' },
      body: Buffer.alloc(0),
    })
    const appended = await write.handler(
      { operationId: 'appendFileUploadChunk', arguments: { box_id: 'b', upload_id: 'u' } },
      undefined,
      {},
    )
    expect(appended).toEqual({
      content: [{ type: 'text', text: '{"upload_offset":1048576}' }],
      structuredContent: { upload_offset: 1048576 },
      isError: false,
    })

    dispatcher.call.mockResolvedValueOnce({
      status: 204,
      contentType: '',
      headers: { 'upload-offset': '0' },
      body: Buffer.alloc(0),
    })
    const zeroOffset = await write.handler(
      { operationId: 'appendFileUploadChunk', arguments: { box_id: 'b', upload_id: 'u' } },
      undefined,
      {},
    )
    expect(zeroOffset).toEqual({
      content: [{ type: 'text', text: '{"upload_offset":0}' }],
      structuredContent: { upload_offset: 0 },
      isError: false,
    })

    dispatcher.call.mockResolvedValueOnce({
      status: 204,
      contentType: '',
      headers: { 'upload-offset': 'not-an-int' },
      body: Buffer.alloc(0),
    })
    const malformedOffset = await write.handler(
      { operationId: 'appendFileUploadChunk', arguments: { box_id: 'b', upload_id: 'u' } },
      undefined,
      {},
    )
    expect(malformedOffset).toEqual({ content: [{ type: 'text', text: 'HTTP 204' }], isError: false })

    dispatcher.call.mockResolvedValueOnce({
      status: 204,
      contentType: '',
      headers: {},
      body: Buffer.alloc(0),
    })
    const completed = await write.handler(
      { operationId: 'completeFileUpload', arguments: { box_id: 'b', upload_id: 'u', body: { total_bytes: 1 } } },
      undefined,
      {},
    )
    expect(completed).toEqual({ content: [{ type: 'text', text: 'HTTP 204' }], isError: false })
  })

  it('preserves retry_after on structured and empty error responses', async () => {
    const { tools, dispatcher } = await registered()
    const write = tools.find((tool) => tool.name === 'write_api_endpoint') as Tool

    dispatcher.call.mockResolvedValueOnce({
      status: 429,
      contentType: 'application/json',
      headers: { 'retry-after': '5' },
      json: {
        error: { message: 'upload capacity exhausted', type: 'ResourceExhaustedError', code: 'upload_capacity' },
      },
      body: Buffer.from('{}'),
    })
    const jsonErr = (await write.handler(
      { operationId: 'createFileUpload', arguments: { box_id: 'b', body: { path: '/tmp' } } },
      undefined,
      {},
    )) as { content: { text: string }[]; structuredContent: Record<string, unknown>; isError: boolean }
    expect(jsonErr.isError).toBe(true)
    expect(jsonErr.structuredContent).toMatchObject({
      error: { code: 'upload_capacity' },
      retry_after: 5,
    })
    expect(JSON.parse(jsonErr.content[0].text)).toEqual(jsonErr.structuredContent)

    dispatcher.call.mockResolvedValueOnce({
      status: 429,
      contentType: '',
      headers: { 'retry-after': '2' },
      body: Buffer.alloc(0),
    })
    const emptyErr = await write.handler(
      { operationId: 'createFileUpload', arguments: { box_id: 'b', body: { path: '/tmp' } } },
      undefined,
      {},
    )
    expect(emptyErr).toEqual({
      content: [{ type: 'text', text: '{"statusCode":429,"message":"HTTP 429","retry_after":2}' }],
      structuredContent: { statusCode: 429, message: 'HTTP 429', retry_after: 2 },
      isError: true,
    })

    dispatcher.call.mockResolvedValueOnce({
      status: 503,
      contentType: 'text/plain',
      headers: { 'retry-after': 'Wed, 21 Oct 2026 07:28:00 GMT' },
      body: Buffer.from('busy'),
    })
    const textDateErr = await write.handler(
      { operationId: 'createFileUpload', arguments: { box_id: 'b', body: { path: '/tmp' } } },
      undefined,
      {},
    )
    expect(textDateErr).toEqual({
      content: [
        { type: 'text', text: '{"statusCode":503,"message":"busy","retry_after":"Wed, 21 Oct 2026 07:28:00 GMT"}' },
      ],
      structuredContent: { statusCode: 503, message: 'busy', retry_after: 'Wed, 21 Oct 2026 07:28:00 GMT' },
      isError: true,
    })

    dispatcher.call.mockResolvedValueOnce({
      status: 201,
      contentType: 'application/json',
      headers: { 'retry-after': '5' },
      json: { upload_id: 'u1' },
      body: Buffer.from('{"upload_id":"u1"}'),
    })
    const okWithRetry = await write.handler(
      { operationId: 'createFileUpload', arguments: { box_id: 'b', body: { path: '/tmp' } } },
      undefined,
      {},
    )
    expect(okWithRetry).toEqual({
      content: [{ type: 'text', text: '{"upload_id":"u1"}' }],
      structuredContent: { upload_id: 'u1' },
      isError: false,
    })
  })
})

/**
 * Every v1 operation an OAuth token may not run. Together with `MCP_OAUTH_OPERATIONS`
 * this classifies the whole v1 surface, so a new spec operation fails here until
 * someone decides whether OAuth callers may reach it.
 */
const API_KEY_ONLY = [
  'createAgent',
  'getAgent',
  'getAgentTurn',
  'closeAgent',
  'sendAgentTurn',
  'getAgentEvents',
  'respondAgentRequest',
  'steerAgentTurn',
  'interruptAgentTurn',
  'enableSsh',
  'configureSsh',
  'exportBox',
  'importBox',
  'createCheckpoint',
  'listCheckpoints',
  'getCheckpoint',
  'removeCheckpoint',
  'attachBox',
  'prepareTunnel',
  'revokeTunnel',
  'updateInboundNetwork',
  'updateOutboundNetwork',
  'listDomains',
  'claimDomain',
  'bindDomain',
  'unbindDomain',
  'getBoxUsage',
  'listRegistries',
  'createRegistry',
  'removeRegistry',
  'listOrganizationSecrets',
  'createOrganizationSecret',
  'deleteOrganizationSecret',
  'listUsers',
  'removeUser',
  'listInvites',
  'createInvite',
  'cancelInvite',
]

describe('MCP OAuth allowlist', () => {
  it('classifies every v1 operation as OAuth-allowed or API-key only', () => {
    const ids = ['box.openapi.yaml', 'admin.openapi.yaml'].flatMap((name) =>
      Object.values(spec(name).paths as Record<string, Record<string, { operationId?: string }>>).flatMap((item) =>
        Object.values(item).flatMap((op) => (op?.operationId ? [op.operationId] : [])),
      ),
    )
    const unclassified = ids.filter((id) => !MCP_OAUTH_OPERATIONS.has(id) && !API_KEY_ONLY.includes(id))
    const both = API_KEY_ONLY.filter((id) => MCP_OAUTH_OPERATIONS.has(id))

    expect({ unclassified, both }).toEqual({ unclassified: [], both: [] })
  })

  it('grants MCP clients exactly the scopes the Auth0 reconciler defines', () => {
    const reconciler = JSON.parse(
      readFileSync(resolve(__dirname, '../../../infra/bootstrap/auth0/mcp-clients.json'), 'utf8'),
    ) as { scopes: string[] }

    expect([...MCP_OAUTH_SCOPES].sort()).toEqual([...reconciler.scopes].sort())
  })
})

describe('servedOperations', () => {
  it('matches spec paths against the routes Express registered', async () => {
    const express = (await import('express')).default
    const app = express()
    app.get('/api/v1/boxes/:boxId', () => undefined)
    app.all('/api/v1/boxes/:boxId/files', () => undefined)
    const served = servedOperations(app as never, (path) => path === '/api/v1/boxes/x/executions/x/attach')

    expect(served({ method: 'get', path: '/api/v1/boxes/{box_id}', webSocket: false })).toBe(true)
    expect(served({ method: 'put', path: '/api/v1/boxes/{box_id}/files', webSocket: false })).toBe(true)
    expect(served({ method: 'delete', path: '/api/v1/boxes/{box_id}', webSocket: false })).toBe(false)
    expect(served({ method: 'post', path: '/api/v1/boxes/{box_id}/snapshots', webSocket: false })).toBe(false)
    expect(served({ method: 'get', path: '/api/v1/boxes/{box_id}/executions/{exec_id}/attach', webSocket: true })).toBe(
      true,
    )
    expect(served({ method: 'get', path: '/api/v1/boxes/{box_id}/attach', webSocket: true })).toBe(false)
  })
})
