/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { once } from 'node:events'
import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { RunnerAdapterV0 } from './runnerAdapter.v0'

describe('RunnerAdapterV0 createBox', () => {
  it.each([0.125, 0.126, 1.001, 1.5, 16])('preserves %s CPUs in create and recover requests', async (cpu) => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const create = jest.fn().mockResolvedValue({ data: {} })
    const recover = jest.fn().mockResolvedValue(undefined)
    ;(adapter as any).boxApiClient = { create, recover }
    const box = { id: 'box-cpu', cpu } as any

    await adapter.createBox(box, 'base')
    await adapter.recoverBox(box)

    expect(create).toHaveBeenCalledWith(expect.objectContaining({ cpuQuota: cpu }))
    expect(recover).toHaveBeenCalledWith('box-cpu', expect.objectContaining({ cpuQuota: cpu }))
  })
  it.each([false, true])('forwards persisted guest privilege %s to the runner', async (privileged) => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1', apiUrl: 'http://runner.invalid', supportsPrivileged: true } as any)
    const create = jest.fn().mockResolvedValue({ data: { daemonVersion: '1.0' } })
    ;(adapter as any).boxApiClient = { create }

    await adapter.createBox({ id: 'box-1', image: 'base', privileged } as any, 'base')

    expect(create).toHaveBeenCalledWith(expect.objectContaining({ privileged }))
  })

  // The runner body carries the row's outbound policy as is; the Daytona-era
  // networkBlockAll / networkAllowList pair is gone from the wire.
  it('sends the outbound policy as the enabled flag and entries', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const create = jest.fn().mockResolvedValue({ data: { daemonVersion: '1.0' } })
    ;(adapter as any).boxApiClient = { create }

    await adapter.createBox(
      {
        id: 'box-1',
        image: 'base',
        env: {},
        outboundEnabled: false,
        outboundAllowNet: ['api.openai.com', '10.0.0.0/8'],
      } as any,
      'base',
    )

    expect(create).toHaveBeenCalledWith(
      expect.objectContaining({ outboundEnabled: false, outboundAllowNet: ['api.openai.com', '10.0.0.0/8'] }),
    )
    expect(create.mock.calls[0][0]).not.toHaveProperty('networkBlockAll')
    expect(create.mock.calls[0][0]).not.toHaveProperty('networkAllowList')
  })

  it('passes secrets through to the runner create body', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const create = jest.fn().mockResolvedValue({ data: { daemonVersion: '1.0' } })
    ;(adapter as any).boxApiClient = { create }

    const box = {
      id: 'box-1',
      image: 'base',
      osUser: 'boxlite',
      cpu: 1,
      gpu: 0,
      mem: 1,
      disk: 3,
      env: {},
      secrets: [
        {
          name: 'openai',
          value: 'sk-test',
          hosts: ['api.openai.com'],
          placeholder: '<BOXLITE_SECRET:openai>',
          headers: { 'x-api-key': '{value}' },
        },
      ],
      outboundEnabled: true,
      outboundAllowNet: undefined,
      authToken: undefined,
      organizationId: undefined,
      region: undefined,
    } as any

    await adapter.createBox(box, 'base')

    expect(create).toHaveBeenCalledWith(
      expect.objectContaining({
        secrets: [
          {
            name: 'openai',
            value: 'sk-test',
            hosts: ['api.openai.com'],
            placeholder: '<BOXLITE_SECRET:openai>',
            headers: { 'x-api-key': '{value}' },
          },
        ],
      }),
    )
  })

  it('sends managed volumes and mount options in the create body', async () => {
    const adapter = new RunnerAdapterV0()
    const create = jest.fn().mockResolvedValue({ data: { daemonVersion: '1.0' } })
    ;(adapter as any).boxApiClient = { create }

    await adapter.createBox(
      {
        id: 'box-1',
        image: 'base',
        volumes: [
          {
            volumeId: 'volume-ro',
            mountPath: '/data',
            readOnly: true,
          },
          {
            volumeId: 'volume-subpath',
            mountPath: '/workspace',
            subpath: 'team/backend',
            readOnly: false,
          },
        ],
      } as any,
      'base',
    )

    expect(create).toHaveBeenCalledWith(
      expect.objectContaining({
        volumes: [
          { volumeId: 'volume-ro', mountPath: '/data', subpath: undefined, readOnly: true },
          { volumeId: 'volume-subpath', mountPath: '/workspace', subpath: 'team/backend', readOnly: false },
        ],
      }),
    )
  })

  /** The caller may pin a curated tag to the build this runner already has. */
  it('sends the image it is handed rather than the one on the box', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const create = jest.fn().mockResolvedValue({ data: { daemonVersion: '1.0' } })
    ;(adapter as any).boxApiClient = { create }
    const pinned = `ghcr.io/boxlite-ai/boxlite-agent-base@sha256:${'a'.repeat(64)}`

    await adapter.createBox({ id: 'box-1', image: 'base' } as any, pinned)

    expect(create).toHaveBeenCalledWith(expect.objectContaining({ image: pinned }))
  })

  it('passes secrets through to the runner recover body', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const recover = jest.fn().mockResolvedValue(undefined)
    ;(adapter as any).boxApiClient = { recover }

    const box = {
      id: 'box-1',
      osUser: 'boxlite',
      cpu: 1,
      gpu: 0,
      mem: 1,
      disk: 3,
      env: {},
      volumes: [],
      secrets: [{ name: 'openai', value: 'sk-test', headers: { 'x-api-key': '{value}' } }],
      outboundEnabled: true,
      outboundAllowNet: undefined,
      errorReason: 'crashed',
    } as any

    await adapter.recoverBox(box)

    expect(recover).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        secrets: [{ name: 'openai', value: 'sk-test', headers: { 'x-api-key': '{value}' } }],
      }),
    )
  })

  it('forwards volume mount options in the recover body', async () => {
    const adapter = new RunnerAdapterV0()
    const recover = jest.fn().mockResolvedValue(undefined)
    ;(adapter as any).boxApiClient = { recover }

    await adapter.recoverBox({
      id: 'box-1',
      volumes: [
        { volumeId: 'volume-ro', mountPath: '/data', readOnly: true },
        { volumeId: 'volume-subpath', mountPath: '/workspace', subpath: 'team/backend', readOnly: false },
      ],
    } as any)

    expect(recover).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({
        volumes: [
          { volumeId: 'volume-ro', mountPath: '/data', subpath: undefined, readOnly: true },
          { volumeId: 'volume-subpath', mountPath: '/workspace', subpath: 'team/backend', readOnly: false },
        ],
      }),
    )
  })
})

describe('RunnerAdapterV0 recoverBox', () => {
  it.each([false, true])('forwards persisted guest privilege %s to the recover request', async (privileged) => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    await adapter.init({ id: 'runner-1', apiUrl: 'http://runner.invalid', supportsPrivileged: true } as any)
    const recover = jest.fn().mockResolvedValue(undefined)
    ;(adapter as any).boxApiClient = { recover }

    await adapter.recoverBox({ id: 'box-1', privileged } as any)

    expect(recover).toHaveBeenCalledWith('box-1', expect.objectContaining({ privileged }))
  })
})

describe('RunnerAdapterV0 privilege support', () => {
  it.each([undefined, false])(
    'rejects privileged create and recovery when runner support is %s',
    async (supportsPrivileged) => {
      const adapter = new RunnerAdapterV0()
      Object.assign(adapter, { config: { get: () => false } })
      await adapter.init({ id: 'runner-1', apiUrl: 'http://runner.invalid', supportsPrivileged } as any)
      const create = jest.fn().mockResolvedValue({ data: {} })
      const recover = jest.fn().mockResolvedValue(undefined)
      ;(adapter as any).boxApiClient = { create, recover }

      const box = { id: 'box-1', privileged: true } as any
      await expect(adapter.createBox(box, 'base')).rejects.toThrow('does not support privileged')
      await expect(adapter.recoverBox(box)).rejects.toThrow('does not support privileged')
      expect(create).not.toHaveBeenCalled()
      expect(recover).not.toHaveBeenCalled()
    },
  )

  it('preserves the capability returned by runner info', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    ;(adapter as any).runnerApiClient = {
      runnerInfo: jest.fn().mockResolvedValue({ data: { supportsPrivileged: true } }),
    }

    expect(await adapter.runnerInfo()).toMatchObject({ supportsPrivileged: true })
  })
})

describe('RunnerAdapterV0 updateNetworkSettings', () => {
  // The network-settings body speaks the same outbound policy as create and
  // recover; the Daytona-era flag pair is not sent.
  it('sends the outbound policy as the enabled flag and entries', async () => {
    const adapter = new RunnerAdapterV0()
    Object.assign(adapter, { config: { get: () => false } })
    const updateNetworkSettings = jest.fn().mockResolvedValue(undefined)
    ;(adapter as any).boxApiClient = { updateNetworkSettings }

    await adapter.updateNetworkSettings('box-1', false, ['api.openai.com', '10.0.0.0/8'])

    const body = updateNetworkSettings.mock.calls[0][1]
    expect(updateNetworkSettings).toHaveBeenCalledWith('box-1', expect.anything())
    expect(body).toEqual(
      expect.objectContaining({ outboundEnabled: false, outboundAllowNet: ['api.openai.com', '10.0.0.0/8'] }),
    )
    expect(body).not.toHaveProperty('networkBlockAll')
    expect(body).not.toHaveProperty('networkAllowList')
  })
})

describe('RunnerAdapterV0 filestore guard', () => {
  const filestoreBox = {
    id: 'box-fs',
    image: 'base',
    volumes: [
      {
        volumeId: 'volume-1',
        mountPath: '/data',
        filestore: { instance: 'ml-scratch', server: '10.0.0.7', export: '/vol1' },
      },
    ],
  } as any

  // Failing loudly is the point: stripping the reference would create a box
  // whose volume silently never mounts on a v0 runner.
  it('refuses createBox for a box referencing a Filestore volume', async () => {
    const adapter = new RunnerAdapterV0()
    await adapter.init({ id: 'runner-1', apiUrl: 'http://runner.invalid', supportsPrivileged: true } as any)

    await expect(adapter.createBox(filestoreBox, 'base')).rejects.toThrow(/requires a v2 runner/)
  })

  it('refuses recoverBox for a box referencing a Filestore volume', async () => {
    const adapter = new RunnerAdapterV0()
    await adapter.init({ id: 'runner-1', apiUrl: 'http://runner.invalid', supportsPrivileged: true } as any)

    await expect(adapter.recoverBox(filestoreBox)).rejects.toThrow(/requires a v2 runner/)
  })
})

describe('RunnerAdapterV0 lifecycle errors', () => {
  it.each([
    {
      row: '[R011]',
      http: 503,
      body: { message: 'Runner host storage is full', code: 'upstream_unavailable' },
      status: 503,
      code: 'upstream_unavailable',
      retryAfter: 5,
    },
    {
      row: '[R158]',
      http: 404,
      body: { message: 'Box missing', code: 'NOT_FOUND' },
      status: 502,
      code: 'upstream_unavailable',
    },
    {
      row: '[R161]',
      http: 401,
      body: { message: 'Invalid bearer token', code: 'UNAUTHORIZED' },
      status: 502,
      code: 'upstream_unavailable',
    },
    { row: '[R164]', http: 504, body: 'gateway timed out', status: 504, code: 'timeout' },
    { row: '[R164]', http: 504, body: { message: 'gateway timed out', statusCode: 500 }, status: 504, code: 'timeout' },
    { row: '[R168]', http: 500, body: { message: 'Internal error' }, status: 500, code: 'internal' },
    { row: '[R168]', http: 503, body: { message: 'Unavailable' }, status: 503, code: 'upstream_unavailable' },
    {
      row: '[R168]',
      http: 500,
      body: { message: 'Internal error', code: 'unsupported_code' },
      status: 502,
      code: 'upstream_unavailable',
    },
    { row: '[R168]', http: 503, body: 'upstream error', status: 502, code: 'upstream_unavailable' },
    { row: '[R168]', http: 505, body: { message: 'Invalid status' }, status: 502, code: 'upstream_unavailable' },
    { row: '[R168]', http: undefined, body: undefined, status: 502, code: 'upstream_unavailable' },
  ])('$row maps Runner status $http and body $body', async ({ http, body, status, code, retryAfter }) => {
    const server = createServer((_request, response) => {
      if (http === undefined) {
        response.destroy()
        return
      }
      const json = typeof body !== 'string'
      response.setHeader('Content-Type', json ? 'application/json' : 'text/plain')
      if (retryAfter) response.setHeader('Retry-After', retryAfter)
      response.writeHead(http).end(json ? JSON.stringify(body) : body)
    })
    const listening = once(server, 'listening')
    server.listen(0, '127.0.0.1')
    await listening
    const adapter = new RunnerAdapterV0()
    try {
      await adapter.init({ apiUrl: `http://127.0.0.1:${(server.address() as AddressInfo).port}` } as never)
      const error = await adapter.boxInfo('assigned-box').catch((error) => error)
      expect(error.getStatus()).toBe(status)
      expect(error.getResponse()).toMatchObject({ code })
      expect(error.retryAfterSeconds).toBe(retryAfter)
    } finally {
      const closed = once(server, 'close')
      server.close()
      server.closeAllConnections()
      await closed
    }
  })

  it('[R167] identifies a missing Runner URL as configuration failure', async () => {
    const adapter = new RunnerAdapterV0()

    await expect(adapter.init({} as never)).rejects.toMatchObject({ status: 500, response: { code: 'config_error' } })
  })
})
