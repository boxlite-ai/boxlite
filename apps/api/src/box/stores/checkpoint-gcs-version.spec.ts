// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { Storage } from '@google-cloud/storage'
import { ConfigService } from '@nestjs/config'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointArchiveStore } from './checkpoint-archive.store'

// Load the SDK's HTTP transport with Node's native ESM loader inside Jest.
jest.mock('teeny-request', () => process.getBuiltinModule('module').createRequire(__filename)('teeny-request'))

it('sends the exact pinned GCS generation on reads, reference updates and deletion', async () => {
  const version = '9007199254740993'
  const requests: Array<[string, string | null, string | null, string | null]> = []
  let metadata = {}
  let metageneration = 1
  const server = createServer(async (req, res) => {
    const params = new URL(req.url!, 'http://localhost').searchParams
    requests.push([
      req.method!,
      params.get('generation'),
      params.get('ifGenerationMatch'),
      params.get('ifMetagenerationMatch'),
    ])
    res.setHeader('Content-Type', 'application/json')
    if (params.get('generation') !== version) {
      res.writeHead(404).end(JSON.stringify({ error: { code: 404, message: 'Version absent' } }))
      return
    }
    if (req.method === 'PATCH') {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      metadata = JSON.parse(Buffer.concat(chunks).toString()).metadata
      metageneration++
    }
    res.end(JSON.stringify({ generation: version, metageneration: String(metageneration), metadata }))
  })
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
  const endpoint = 'http://127.0.0.1:' + (server.address() as AddressInfo).port
  const client = new Storage({ apiEndpoint: endpoint, projectId: 'test', retryOptions: { autoRetry: false } })
  const bucket = client.bucket('checkpoint-tests')
  const getBucket = jest.spyOn(Storage.prototype, 'bucket').mockReturnValue(bucket)
  try {
    const prefix = 'gs://checkpoint-tests/checkpoints/'
    const checkpoint = { organizationId: 'org', id: 'cp', arcPath: prefix + 'org/cp/archive.boxlite' } as Checkpoint
    const store = new CheckpointArchiveStore({ get: () => ({ archivePrefix: prefix }) } as unknown as ConfigService)
    await store.remove(checkpoint, version)
    expect(requests).toEqual([
      ['GET', version, null, null],
      ['PATCH', version, version, '1'],
      ['GET', version, null, null],
      ['DELETE', version, version, '2'],
    ])
  } finally {
    getBucket.mockRestore()
    server.closeAllConnections()
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
})
