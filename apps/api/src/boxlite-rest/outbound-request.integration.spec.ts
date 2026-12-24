/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { randomUUID } from 'node:crypto'
import type { AddressInfo } from 'node:net'
import { Controller, INestApplication, Post, Put } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import type { NextFunction, Request, Response } from 'express'
import { BodyParserErrorModule } from '../common/modules/body-parser-error.module'
import { useApiBodyParsers } from '../mcp/mcp-body'
import { BoxRequestReplayService } from './box-request-replay.service'
import { RequestReplayInterceptor } from './request-replay.interceptor'

const dispatch = jest.fn(() => ({ applied: true }))

@Controller(['v1/boxes', 'v1/:prefix/boxes'])
class BoxWriteProbe {
  @Post()
  create() {
    return dispatch()
  }

  @Put(':boxId/network/outbound')
  replace() {
    return dispatch()
  }
}

describe('Box create and outbound PUT before request replay', () => {
  let app: INestApplication
  let base: string
  const session = jest.fn(async () => ({ response: { status: 200, body: '{"replayed":true}' } }))

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      imports: [BodyParserErrorModule],
      controllers: [BoxWriteProbe],
      providers: [RequestReplayInterceptor, { provide: BoxRequestReplayService, useValue: { session } }],
    }).compile()
    app = module.createNestApplication({ bodyParser: false })
    app.setGlobalPrefix('api')
    useApiBodyParsers(app)
    app.use((req: Request, _res: Response, next: NextFunction) => {
      Object.assign(req, { user: { organizationId: 'org', userId: 'member' } })
      next()
    })
    app.useGlobalInterceptors(app.get(RequestReplayInterceptor))
    await app.listen(0, '127.0.0.1')
    base = 'http://127.0.0.1:' + (app.getHttpServer().address() as AddressInfo).port
  })
  beforeEach(() => {
    dispatch.mockClear()
    session.mockClear()
  })
  afterAll(async () => app.close())

  const send = (path: string, body: string | Buffer, headers: Record<string, string>) =>
    fetch(base + path, {
      method: path.endsWith('/boxes') ? 'POST' : 'PUT',
      headers: { 'content-type': 'application/json', ...headers },
      body: typeof body === 'string' ? body : new Uint8Array(body),
    })

  for (const prefix of ['/api/v1', '/api/v1/org']) {
    const create = prefix + '/boxes'
    const put = create + '/b/network/outbound'
    for (const keyed of [false, true]) {
      const headers: Record<string, string> = keyed ? { 'Idempotency-Key': randomUUID() } : {}
      it.each(['If-Match', 'X-Boxlite-Outbound-Revision', 'X-Boxlite-Box-Updated-At-Ms'])(
        'rejects %s before dispatch or cached success on ' + put + ' keyed=' + keyed,
        async (header) => {
          const response = await send(put, '{"mode":"enabled"}', { ...headers, [header]: '"revision"' })
          expect(response.status).toBe(400)
          expect(session).not.toHaveBeenCalled()
          expect(dispatch).not.toHaveBeenCalled()
        },
      )
      it.each([
        '{}',
        '{"proxy":"corp","mode":"enabled"}',
        '{"allow_net":[],"proxy":null}',
        '{"deny_net":[],"proxy":"corp"}',
        '{"mode":"enabled","deny_net":null}',
        '{"proxy":false}',
        '{"proxy":""}',
        '{"proxy":"Bad"}',
        '{"proxy":"corp","extra":1}',
        '{"proxy":"corp","__proto__":{}}',
        '{"proxy":"corp","udp":"proxy"}',
        '{"mode":"disabled","udp":"proxy"}',
        '{"mode":"enabled","udp":"direct"}',
        '{"mode":"enabled","udp":null}',
        '{"mode":"enabled","allow_net":null}',
        '{"mode":"disabled","revision":1}',
      ])('rejects ambiguous policy %s before replay on ' + put + ' keyed=' + keyed, async (body) => {
        const response = await send(put, body, headers)
        expect(response.status).toBe(400)
        expect(session).not.toHaveBeenCalled()
        expect(dispatch).not.toHaveBeenCalled()
      })
      it.each([
        [create, '{"network":{"outbound":{"proxy":"private","pr\\u006fxy":null}}}'],
        [create, '{"volumes":[{"name":"one","name":"two"}]}'],
        [put, '{"proxy":"private","proxy":null}'],
        [put + '/', '{"mode":"enabled","\\u006dode":"disabled"}'],
      ])('rejects duplicate members on %s keyed=' + keyed, async (path, body) => {
        const response = await send(path, body, headers)
        expect(response.status).toBe(400)
        expect(await response.text()).not.toContain('private')
        expect(session).not.toHaveBeenCalled()
        expect(dispatch).not.toHaveBeenCalled()
      })
    }
    it.each(['proxy', 'blocked'])(
      'allows an explicit UDP preference on a complete enabled policy %s ' + put,
      async (udp) => {
        const response = await send(
          put,
          JSON.stringify({ mode: 'enabled', allow_net: ['example.org:443'], deny_net: ['1.1.1.1:8443'], udp }),
          { 'Idempotency-Key': randomUUID() },
        )
        expect(await response.json()).toEqual({ replayed: true })
        expect(session).toHaveBeenCalledTimes(1)
      },
    )
    it('inspects decoded UTF-16 JSON on ' + put, async () => {
      const body = Buffer.from('{"proxy":"edge","proxy":null}', 'utf16le')
      const response = await send(put, body, { 'content-type': 'application/json; charset=utf-16le' })
      expect(response.status).toBe(400)
      expect(dispatch).not.toHaveBeenCalled()
    })
    it('keeps distinct objects, quoted text and ordinary replay on ' + create, async () => {
      const body = JSON.stringify({ labels: [{ name: 'one' }, { name: 'two' }], value: '"name":{}\\' })
      expect((await send(create, body, {})).status).toBe(201)
      expect(await (await send(put, '{"mode":"enabled"}', { 'Idempotency-Key': randomUUID() })).json()).toEqual({
        replayed: true,
      })
      expect(session).toHaveBeenCalledTimes(1)
      expect(dispatch).toHaveBeenCalledTimes(1)
    })
  }
})
