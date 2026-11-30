/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { randomUUID } from 'node:crypto'
import { createServer, Server } from 'node:http'
import { AddressInfo } from 'node:net'
import { DataSource } from 'typeorm'
import { BoxSecretCleanup1796083200000 } from '../../migrations/pre-deploy/1796083200000-box-secret-cleanup-migration'
import { SecretServerClient } from './secret-server-client'
import { BoxSecretCleanupService, reserveBoxSecretTransfer } from './box-secret-cleanup.service'

const suite = process.env.DB_HOST ? describe : describe.skip

suite('Box secret cleanup with PostgreSQL and the write HTTP client', () => {
  const org = randomUUID()
  const box = 'Box123456789'
  const schema = 'box_secrets_' + randomUUID().replaceAll('-', '')
  let db: DataSource
  let server: Server
  let worker: BoxSecretCleanupService
  let ownerPage: { organization_id: string; box_id: string }[]
  let status: number
  const calls: unknown[] = []
  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE box(id text PRIMARY KEY, "organizationId" uuid, state text, secrets jsonb)')
    const runner = db.createQueryRunner()
    try {
      await new BoxSecretCleanup1796083200000().up(runner)
    } finally {
      await runner.release()
    }
    server = createServer((req, res) => {
      calls.push([req.method, req.url, req.headers['x-boxlite-organization-id'], req.headers.authorization])
      if (req.method === 'GET') {
        res.writeHead(200).end(JSON.stringify(ownerPage))
        return
      }
      res.writeHead(status).end()
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const config = {
      'secretServer.enabled': true,
      'secretServer.reconcileOwners': true,
      'secretServer.devToken': 'test-token',
      'secretServer.url': `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    }
    worker = new BoxSecretCleanupService(db, new SecretServerClient({ get: (k) => config[k] } as never))
  })
  beforeEach(async () => {
    await db.query('TRUNCATE box, box_secret_cleanup')
    calls.length = 0
    status = 204
  })
  afterAll(async () => {
    server?.closeAllConnections()
    if (server) await new Promise<void>((resolve) => server.close(() => resolve()))
    if (db?.isInitialized) {
      await db.query(`DROP SCHEMA "${schema}" CASCADE`)
      await db.destroy()
    }
  })
  const due = () => db.query('UPDATE box_secret_cleanup SET available_at=now()')
  const tasks = () => db.query('SELECT attempts, creating, available_at > now() AS delayed FROM box_secret_cleanup')
  const insert = (state: string) =>
    db.query('INSERT INTO box VALUES ($1,$2,$3,$4)', [box, org, state, JSON.stringify([{ secretId: randomUUID() }])])

  it('retains across stop and restart, retries a failed delivery after deletion, and acknowledges once', async () => {
    await insert('started')
    for (const state of ['stopped', 'started', 'error']) {
      await db.query('UPDATE box SET state=$1', [state])
      await worker.deliver()
    }
    expect(calls).toEqual([])
    await db.query("UPDATE box SET state='destroyed'")
    status = 503
    await worker.deliver()
    expect(await tasks()).toEqual([{ attempts: 1, creating: false, delayed: true }])
    await db.query('DELETE FROM box')
    await worker.deliver()
    expect(calls).toHaveLength(1)
    await due()
    status = 204
    await worker.deliver()
    await worker.deliver()
    expect(await tasks()).toEqual([])
    const deletion = ['DELETE', '/internal/v1/boxes/' + box + '/secrets', org, 'Bearer test-token']
    expect(calls).toEqual([deletion, deletion])
  })

  it('skips a locked creator, then retires an abandoned transfer and rejects a delayed creator', async () => {
    const claim = await reserveBoxSecretTransfer(db.manager, org, box)
    await due()
    await expect(
      db.transaction(async (manager) => {
        await claim(manager)
        await worker.deliver()
        expect(calls).toHaveLength(0)
        throw new Error('insert failed after transfer')
      }),
    ).rejects.toThrow('insert failed after transfer')
    await worker.deliver()
    expect(calls).toHaveLength(1)
    await expect(db.transaction(claim)).rejects.toThrow('expired')
  })

  it('scans old owners, keeping recoverable Boxes and reservations, and resumes from the durable cursor', async () => {
    await insert('error')
    const pending = 'BoxPending01'
    const orphan = 'BoxAbsent001'
    await reserveBoxSecretTransfer(db.manager, org, pending)
    ownerPage = [orphan, pending, box].map((box_id) => ({ organization_id: org, box_id }))
    await worker.reconcileOwners()
    await worker.deliver()
    expect(calls[1]).toEqual(['DELETE', '/internal/v1/boxes/' + orphan + '/secrets', org, 'Bearer test-token'])
    ownerPage = []
    await worker.reconcileOwners()
    expect(calls[2][1]).toBe('/internal/v1/box-secret-owners?organization_id=' + org + '&box_id=' + box)
    await worker.reconcileOwners()
    expect(calls).toHaveLength(3)
    expect(await tasks()).toEqual([{ attempts: 0, creating: true, delayed: true }])
  })

  it('commits the Box and releases the reservation together when creation wins', async () => {
    const claim = await reserveBoxSecretTransfer(db.manager, org, box)
    await due()
    await db.transaction(async (manager) => {
      await claim(manager)
      await manager.query("INSERT INTO box VALUES ($1,$2,'started','[]')", [box, org])
    })
    await worker.deliver()
    expect(await tasks()).toEqual([])
    expect(calls).toEqual([])
  })
})
