/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ArgumentsHost, HttpException, UnauthorizedException } from '@nestjs/common'
import Ajv2020 from 'ajv/dist/2020'
import addFormats from 'ajv-formats'
import express from 'express'
import { once } from 'node:events'
import type { AddressInfo } from 'node:net'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse } from 'yaml'
import { AllExceptionsFilter } from '../filters/all-exceptions.filter'
import { isProxyCredentialWrite, parseProxyCredentialWrite } from '../box/outbound-proxy/proxy-registry-body'
import { proxyPatch } from '../box/outbound-proxy/proxy-registration.input'

const adminId = 'https://contract.test/admin.openapi.yaml'
const admin = parse(readFileSync(resolve(__dirname, '../../../../openapi/admin.openapi.yaml'), 'utf8'))
const box = parse(readFileSync(resolve(__dirname, '../../../../openapi/box.openapi.yaml'), 'utf8'))
const ajv = addFormats(new Ajv2020({ strict: false, allErrors: true }))
ajv.addSchema({ components: admin.components, paths: admin.paths }, adminId)
ajv.addSchema({ components: box.components }, new URL('./box.openapi.yaml', adminId).href)

describe('organization proxy update contract', () => {
  const registration_id = '4071a5f8-fa8d-436e-a628-2f69c0ef491a'
  const url = 'https://proxy.example'
  const credential = { username: 'example', password: 'example' }
  it.each([
    [{}, false],
    [{ url }, false],
    [{ credential: null }, false],
    [{ registration_id, url }, true],
    [{ url, registration_id, credential }, true],
    [{ url, credential }, false],
    [{ registration_id, credential }, false],
    [{ registration_id, credential: null }, true],
    [{ url, registration_id, credential, revision: 3 }, false],
  ] as const)('validates PATCH %j in the schema and API', (body, allowed) => {
    const validate = ajv.getSchema(`${adminId}#/components/schemas/UpdateOutboundProxy`)
    if (!validate) throw new Error('Missing proxy update schema')
    expect(validate(body)).toBe(allowed)
    if (allowed) expect(() => proxyPatch(body)).not.toThrow()
    else expect(() => proxyPatch(body)).toThrow()
  })
})

type Operation = { responses?: Record<string, { $ref?: string }> }
const errors = Object.entries(admin.paths).flatMap(([path, item]) =>
  Object.entries(item as Record<string, Operation>).flatMap(([method, operation]) =>
    Object.entries(operation.responses ?? {})
      .filter(([status]) => /^4\d\d$/.test(status))
      .map(([status, response]) => {
        const pointer = path.replace(/~/g, '~0').replace(/\//g, '~1')
        const responseRef = response.$ref
          ? new URL(response.$ref, adminId).href
          : `${adminId}#/paths/${pointer}/${method}/responses/${status}`
        return { path, method, status: Number(status), schemaRef: `${responseRef}/content/application~1json/schema` }
      }),
  ),
)

describe('Admin API error contract', () => {
  it.each(errors)(
    '$method $path documents the actual $status response',
    async ({ path, method, status, schemaRef }) => {
      const validate = ajv.getSchema(schemaRef)
      if (!validate) throw new Error(`Missing Admin API error schema: ${schemaRef}`)

      const json = jest.fn()
      const sendStatus = jest.fn().mockReturnValue({ json })
      const filter = new AllExceptionsFilter({ incrementFailedAuth: jest.fn().mockResolvedValue(undefined) } as never)
      const url = `/api/v1${path.replace('{prefix}', 'org-1').replace('{name}', 'office')}`
      // These failures originate before Nest dispatch. Exercise the parser that
      // emits the redacted response rather than synthesizing an HttpException.
      if (isProxyCredentialWrite(method, url) && (status === 413 || status === 415)) {
        const server = express().use(parseProxyCredentialWrite).listen(0, '127.0.0.1')
        try {
          await once(server, 'listening')
          const { port } = server.address() as AddressInfo
          const response = await fetch(`http://127.0.0.1:${port}${url}`, {
            method: method.toUpperCase(),
            headers: { 'Content-Type': status === 413 ? 'application/json' : 'text/plain' },
            body: JSON.stringify({ password: 'redaction-marker', extra: 'x'.repeat(status === 413 ? 103000 : 1) }),
          })
          expect(response.status).toBe(status)
          const body = await response.json()
          expect(validate(body)).toBe(true)
          expect(body.statusCode).toBe(status)
          expect(JSON.stringify(body)).not.toContain('redaction-marker')
          expect(validate({ message: body.message })).toBe(false)
          expect(validate({ ...body, error: 'Conflict' })).toBe(false)
        } finally {
          server.close()
        }
        return
      }
      const setHeader = jest.fn()
      const host = {
        switchToHttp: () => ({
          getResponse: () => ({ status: sendStatus, getHeader: jest.fn(), hasHeader: () => false, setHeader }),
          getRequest: () => ({ path: url, url }),
        }),
      } as ArgumentsHost
      const exception =
        status === 401
          ? new UnauthorizedException('Invalid credentials')
          : new HttpException(
              { message: ['Request refused', 'Check organization access'], code: 'request_refused' },
              status,
            )

      await filter.catch(exception, host)

      if (status === 401 && path.includes('/proxies')) {
        expect(setHeader).toHaveBeenCalledWith('WWW-Authenticate', 'Bearer')
      }
      expect(sendStatus).toHaveBeenCalledWith(status)
      expect(json).toHaveBeenCalledTimes(1)
      const body = json.mock.calls[0][0]
      expect(validate(body)).toBe(true)
      expect(validate({ error: { message: body.error.message } })).toBe(false)
      // Hosted Box APIs send a flat error; Admin clients never receive that shape.
      expect(validate({ statusCode: status, error: 'Conflict', message: body.error.message })).toBe(false)
    },
  )
})
