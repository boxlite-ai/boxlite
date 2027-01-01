// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { createServer, type IncomingHttpHeaders, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import React, { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiClient } from '@/api/apiClient'
import * as cloudBox from '@/lib/cloudBox'
import type { DashboardConfig } from '@/types/DashboardConfig'
import { AxiosError, AxiosHeaders } from 'axios'
import { getBoxesQueryKey } from '../useBoxes'
import { useBoxQuery } from '../queries/useBoxQuery'
import { useCreateBoxMutation } from './useCreateBoxMutation'

const context = vi.hoisted(() => ({
  api: null as ApiClient | null,
  organization: { id: 'org-1' } as { id: string } | null,
}))
vi.mock('../useApi', () => ({ useApi: () => context.api }))
vi.mock('../useSelectedOrganization', () => ({
  useSelectedOrganization: () => ({ selectedOrganization: context.organization }),
}))

function axiosFailure(status: number, boxId: string): AxiosError {
  return new AxiosError(`Request failed with status code ${status}`, String(status), undefined, undefined, {
    status,
    data: { boxId },
    statusText: '',
    headers: {},
    config: { headers: new AxiosHeaders() },
  })
}

describe('useCreateBoxMutation startup timeout recovery', () => {
  let server: Server
  let apiUrl: string
  let root: Root
  let client: QueryClient
  let mutation: ReturnType<typeof useCreateBoxMutation>
  let postStatus: number, getStatus: number
  let postBody: unknown
  let box: { id: string; state: string; errorReason?: string }
  let requests: Array<{ method?: string; url?: string; headers: IncomingHttpHeaders }>

  beforeAll(async () => {
    server = createServer((req, res) => {
      res.setHeader('Access-Control-Allow-Origin', '*')
      res.setHeader(
        'Access-Control-Allow-Headers',
        'authorization, content-type, x-boxlite-organization-id, x-boxlite-source',
      )
      if (req.method === 'OPTIONS') {
        res.writeHead(204).end()
        return
      }
      requests.push({ method: req.method, url: req.url, headers: req.headers })
      req.resume()
      res.setHeader('Content-Type', 'application/json')
      res.writeHead(req.method === 'POST' ? postStatus : getStatus)
      res.end(
        JSON.stringify(req.method === 'POST' ? postBody : getStatus === 200 ? box : { message: 'Box unavailable' }),
      )
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    apiUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}/api`
  })

  afterAll(async () => {
    await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
  })

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true
    requests = []
    postStatus = 408
    getStatus = 200
    postBody = { message: 'Startup is still pending', boxId: 'box-1' }
    box = { id: 'box-1', state: 'creating' }
    context.organization = { id: 'org-1' }
    context.api = new ApiClient({ apiUrl } as DashboardConfig, 'test-token')
    client = new QueryClient({ defaultOptions: { mutations: { retry: false }, queries: { retryDelay: 0 } } })
    client.setQueryData(getBoxesQueryKey('org-1'), [])
    client.setQueryData(getBoxesQueryKey('org-2'), [])
    root = createRoot(document.createElement('div'))
  })

  afterEach(() => {
    act(() => root.unmount())
    client.clear()
    vi.restoreAllMocks()
  })

  async function submit() {
    function Probe() {
      mutation = useCreateBoxMutation()
      return null
    }
    act(() =>
      root.render(
        <QueryClientProvider client={client}>
          <Probe />
        </QueryClientProvider>,
      ),
    )
    let created!: { id: string }
    await act(async () => {
      created = await mutation.mutateAsync({ image: 'docker.io/unclecode/crawl4ai:latest' })
    })
    return created
  }

  async function openDetails(id: string) {
    let details!: ReturnType<typeof useBoxQuery>
    function Details() {
      details = useBoxQuery(id)
      return null
    }
    await act(async () => {
      root.render(
        <QueryClientProvider client={client}>
          <Details />
        </QueryClientProvider>,
      )
    })
    await vi.waitFor(() => expect(details.isPending).toBe(false))
    return details
  }

  it.each(['creating', 'started', 'error'])(
    'reads the created Box after 408 and preserves its %s state',
    async (state) => {
      box.state = state
      if (state === 'error') box.errorReason = 'Image startup failed'

      const created = await submit()
      expect((await openDetails(created.id)).data).toEqual(box)

      expect(requests.map(({ method, url }) => [method, url])).toEqual([
        ['POST', '/api/v1/org-1/boxes'],
        ['GET', '/api/box/box-1'],
      ])
      expect(requests.every(({ headers }) => headers.authorization === 'Bearer test-token')).toBe(true)
      expect(requests[1].headers['x-boxlite-organization-id']).toBe('org-1')
      expect(client.getQueryState(getBoxesQueryKey('org-1'))?.isInvalidated).toBe(true)
      expect(client.getQueryState(getBoxesQueryKey('org-2'))?.isInvalidated).toBe(false)
    },
  )

  it('keeps normal 201 creation on the same scoped read path', async () => {
    postStatus = 201
    postBody = { box_id: 'box-1', status: 'running' }
    box.state = 'started'
    const created = await submit()
    expect((await openDetails(created.id)).data).toEqual(box)
    expect(requests.map(({ method }) => method)).toEqual(['POST', 'GET'])
  })

  it.each([undefined, '', 123, { id: 'box-1' }])('does not recover a 408 without a valid Box ID: %p', async (boxId) => {
    postBody = { message: 'Timed out waiting for box box-1 to reach started', boxId }
    await expect(submit()).rejects.toMatchObject({ statusCode: 408 })
    expect(requests.map(({ method }) => method)).toEqual(['POST'])
  })

  it('does not navigate with a missing ID from a malformed create response', async () => {
    postStatus = 201
    postBody = { status: 'running' }
    await expect(submit()).rejects.toThrow('Missing Box ID')
    expect(requests.map(({ method }) => method)).toEqual(['POST'])
  })

  it.each([400, 403, 409, 429, 502, 504])('preserves HTTP %s failures even if an ID is present', async (status) => {
    postStatus = status
    await expect(submit()).rejects.toMatchObject({ statusCode: status })
    expect(requests.map(({ method }) => method)).toEqual(['POST'])
  })

  it.each([201, 408])('keeps the Box ID after HTTP %i and retries only the failed read', async (status) => {
    postStatus = status
    if (status === 201) postBody = { box_id: 'box-1', status: 'running' }
    getStatus = 503
    const creation = submit()
    await expect(creation).resolves.toMatchObject({ id: 'box-1' })
    expect(requests.map(({ method }) => method)).toEqual(['POST'])
    expect(client.getQueryState(getBoxesQueryKey('org-1'))?.isInvalidated).toBe(true)
    const details = await openDetails((await creation).id)
    expect(details.error?.message).toBe('Box unavailable')
    getStatus = 200
    await act(async () => {
      expect((await details.refetch()).data).toEqual(box)
    })
    expect(requests.filter(({ method }) => method === 'POST')).toHaveLength(1)
    expect(requests.slice(1).every((request) => request.method === 'GET' && request.url === '/api/box/box-1')).toBe(
      true,
    )
  })

  it('recovers a raw Axios 408 through the returned Box ID', async () => {
    const create = vi.spyOn(cloudBox, 'createBoxViaBoxApi').mockRejectedValueOnce(axiosFailure(408, 'box-1'))

    const created = await submit()
    expect((await openDetails(created.id)).data).toEqual(box)

    expect(create).toHaveBeenCalledOnce()
    expect(requests.map(({ method, url }) => [method, url])).toEqual([['GET', '/api/box/box-1']])
  })

  it.each([
    ['a raw Axios non-408 response', axiosFailure(409, 'box-1')],
    ['a non-Axios failure', new Error('Connection closed')],
  ])('preserves %s without a follow-up read', async (_name, error) => {
    vi.spyOn(cloudBox, 'createBoxViaBoxApi').mockRejectedValueOnce(error)

    await expect(submit()).rejects.toBe(error)

    expect(requests).toEqual([])
  })

  it('sends no request without an organization', async () => {
    context.organization = null
    await expect(submit()).rejects.toThrow('Missing organization')
    expect(requests).toEqual([])
  })
})
