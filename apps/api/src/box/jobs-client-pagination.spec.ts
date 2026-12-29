// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import axios from 'axios'
import { Configuration, JobsApi, JobStatus } from '@boxlite-ai/api-client'

describe('generated JobsApi pagination', () => {
  it('keeps pagination and Axios options in place with and without worker capabilities', async () => {
    const requests: unknown[] = []
    const server = createServer(async (request, response) => {
      const url = new URL(request.url!, 'http://localhost')
      let body = ''
      for await (const chunk of request) body += chunk
      requests.push({
        method: request.method,
        path: url.pathname,
        query: Object.fromEntries(url.searchParams),
        accept: request.headers.accept,
        test: request.headers['x-test'],
        body,
      })
      response.setHeader('Content-Type', 'application/json')
      response.end('{}')
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
      const { port } = server.address() as AddressInfo
      const config = new Configuration({ basePath: `http://127.0.0.1:${port}` })
      const jobs = new JobsApi(config, undefined, axios.create({ proxy: false }))
      const options = { headers: { 'X-Test': 'options' } }
      const params = { capabilities: 'filestore,extended-outbound' }
      const cursor = '00000000-0000-4000-8000-000000000099'
      await jobs.listJobs(2, 10, JobStatus.IN_PROGRESS, 20, options)
      await jobs.listJobs(2, 10, JobStatus.IN_PROGRESS, 20, cursor, options)
      await jobs.listJobs(2, 10, JobStatus.IN_PROGRESS, 20, cursor, 'box-resize', options)
      await jobs.listJobs(2, 10, JobStatus.IN_PROGRESS, 20, cursor, { ...options, params })
      await jobs.getJob(cursor, options)
      await jobs.getJob(cursor, { ...options, params })
      const page = { page: '2', limit: '10', status: 'IN_PROGRESS', offset: '20' }
      const get = { method: 'GET', accept: 'application/json', test: 'options', body: '' }
      expect(requests).toEqual([
        { ...get, path: '/jobs', query: page },
        { ...get, path: '/jobs', query: { ...page, afterId: cursor } },
        { ...get, path: '/jobs', query: { ...page, afterId: cursor, capabilities: 'box-resize' } },
        { ...get, path: '/jobs', query: { ...page, afterId: cursor, ...params } },
        { ...get, path: `/jobs/${cursor}`, query: {} },
        { ...get, path: `/jobs/${cursor}`, query: params },
      ])
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })
})
