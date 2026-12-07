// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { join } from 'node:path'
import axios, { RawAxiosRequestConfig } from 'axios'
import { parse } from 'yaml'
import { Configuration, UsersApi, UsersApiAxiosParamCreator, UsersApiFactory, UsersApiFp } from '@boxlite-ai/api-client'
import { ReferralRegistrationException } from '../exceptions/referral-registration.exception'

describe('getAuthenticatedUser request options', () => {
  const requests: { method: string; path: string; referral?: string | string[] }[] = []
  const timeouts: (number | undefined)[] = []
  const server = createServer((req, res) => {
    requests.push({ method: req.method!, path: req.url!, referral: req.headers['x-boxlite-referral-code'] })
    res.writeHead(200, { 'Content-Type': 'application/json' }).end('{}')
  })
  const transport = axios.create({ proxy: false })
  let config: Configuration

  beforeAll(async () => {
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    config = new Configuration({ basePath: `http://127.0.0.1:${(server.address() as AddressInfo).port}/api` })
    transport.interceptors.request.use((request) => {
      timeouts.push(request.timeout)
      return request
    })
  })

  afterAll(async () => {
    await new Promise<void>((resolve) => server.close(() => resolve()))
  })

  const clients = {
    class: (options: RawAxiosRequestConfig) => new UsersApi(config, undefined, transport).getAuthenticatedUser(options),
    factory: (options: RawAxiosRequestConfig) =>
      UsersApiFactory(config, undefined, transport).getAuthenticatedUser(options),
    fp: async (options: RawAxiosRequestConfig) => (await UsersApiFp(config).getAuthenticatedUser(options))(transport),
    requestCreator: async (options: RawAxiosRequestConfig) => {
      const request = await UsersApiAxiosParamCreator(config).getAuthenticatedUser(options)
      return transport.request({ ...request.options, baseURL: config.basePath, url: request.url })
    },
  }

  it.each(Object.entries(clients))(
    '%s sends the referral header only when supplied and preserves request options',
    async (_name, getUser) => {
      requests.length = 0
      timeouts.length = 0
      const controller = new AbortController()
      const options = { signal: controller.signal, timeout: 10_000 }
      await getUser(options)
      await getUser({ ...options, headers: { 'X-BoxLite-Referral-Code': 'ABCD2345EF' } })
      expect(requests).toEqual([
        { method: 'GET', path: '/api/users/me', referral: undefined },
        { method: 'GET', path: '/api/users/me', referral: 'ABCD2345EF' },
      ])
      expect(timeouts).toEqual([10_000, 10_000])
      controller.abort()
      await expect(getUser(options)).rejects.toMatchObject({ code: 'ERR_CANCELED' })
      expect(requests).toHaveLength(2)
    },
  )
})

describe('getAuthenticatedUser OpenAPI contract', () => {
  const spec = parse(readFileSync(join(__dirname, '../../../libs/api-client-go/api/openapi.yaml'), 'utf8'))
  const operation = spec.paths['/users/me'].get

  it('publishes the optional referral header', () => {
    expect(operation.parameters).toContainEqual(
      expect.objectContaining({ in: 'header', name: 'X-BoxLite-Referral-Code', required: false }),
    )
  })

  it.each(['invalid_referral_code', 'referral_email_required', 'referral_conflict', 'referral_unavailable'] as const)(
    'documents the %s response',
    (code) => {
      const error = new ReferralRegistrationException(code)
      const response = operation.responses[error.getStatus()]
      expect(response?.description).toContain(code)
      expect(response.content['application/json'].examples[code].value).toMatchObject(error.getResponse())
    },
  )
})
