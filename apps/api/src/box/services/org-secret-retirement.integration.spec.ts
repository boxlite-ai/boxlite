/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { randomUUID } from 'node:crypto'
import { NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { DataSource, EntityManager } from 'typeorm'
import { OrgSecretRetirement1796169600000 } from '../../migrations/pre-deploy/1796169600000-org-secret-retirement-migration'
import { OrgSecretRetirementService } from './org-secret-retirement.service'
import { SecretServerClient } from './secret-server-client'

const suite = process.env.DB_HOST ? describe : describe.skip

suite.each(['read committed', 'repeatable read'])(
  'organization secret retirement with PostgreSQL (%s)',
  (isolation) => {
    const org = randomUUID()
    const foreign = randomUUID()
    const id = randomUUID()
    const schema = 'org_secret_' + randomUUID().replaceAll('-', '')
    let db: DataSource
    let service: OrgSecretRetirementService
    const store = { enabled: true, checkOrganizationSecret: jest.fn(), deleteOrganizationSecret: jest.fn() }
    const bind = (manager: EntityManager, state = 'started', secret: string = id) =>
      manager.query('INSERT INTO box VALUES ($1,$2,$3,$4) RETURNING id', [
        randomUUID(),
        org,
        state,
        JSON.stringify([{ secretId: secret }]),
      ])

    beforeAll(async () => {
      db = await new DataSource({
        type: 'postgres',
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: process.env.DB_DATABASE,
        extra: {
          options: `-c search_path=${schema} -c default_transaction_isolation=${isolation.replace(' ', '\\ ')}`,
        },
      }).initialize()
      await db.query(`CREATE SCHEMA "${schema}"`)
      await db.query('CREATE TABLE box(id text PRIMARY KEY, "organizationId" uuid, state text, secrets jsonb)')
      const migration = db.createQueryRunner()
      try {
        await new OrgSecretRetirement1796169600000().up(migration)
      } finally {
        await migration.release()
      }
      service = new OrgSecretRetirementService(db, store as unknown as SecretServerClient)
    })
    beforeEach(async () => {
      await db.query('TRUNCATE box, org_secret_retirement')
      store.checkOrganizationSecret.mockReset().mockResolvedValue(undefined)
      store.deleteOrganizationSecret.mockReset().mockResolvedValue(undefined)
    })
    afterAll(async () => {
      if (db?.isInitialized) {
        await db.query(`DROP SCHEMA "${schema}" CASCADE`)
        await db.destroy()
      }
    })

    const live = process.env.SECRET_SERVER_URL && process.env.SECRET_SERVER_DEV_TOKEN ? it : it.skip
    live('manages a shared secret through the real write service with two Box records', async () => {
      const config = {
        'secretServer.enabled': true,
        'secretServer.url': process.env.SECRET_SERVER_URL,
        'secretServer.devToken': process.env.SECRET_SERVER_DEV_TOKEN,
      }
      const client = new SecretServerClient({ get: (key) => config[key] } as never)
      const removal = new OrgSecretRetirementService(db, client)
      const policy = {
        hosts: ['service.example'],
        headers: { 'X-Key': '{value}' },
        placeholder: 'shared-marker',
      }
      const secret = { name: 'shared', value: 'integration-value', ...policy }
      const shared = await client.createOrganizationSecret(org, 'test', secret)
      const listed = { ...shared, ...policy }
      expect(await client.listOrganizationSecrets(org, undefined, 2)).toEqual([listed])
      expect(await client.listOrganizationSecrets(foreign, undefined, 2)).toEqual([])
      await expect(removal.remove(foreign, shared.id)).rejects.toMatchObject({ status: 404 })
      const boxID = 'A' + randomUUID().replaceAll('-', '').slice(0, 11)
      const [privateRef] = await client.storeBoxSecrets(boxID, org, 'test', [{ ...secret, name: 'private' }])
      const resolve = () => client.resolveForBox(org, [{ secret: 'shared' }])
      const sharedRef = await resolve()
      const insert = (box: string, refs: unknown[]) =>
        db.query("INSERT INTO box VALUES ($1,$2,'started',$3)", [box, org, JSON.stringify(refs)])
      await insert(boxID, [privateRef, ...sharedRef])
      await insert('B', await resolve())
      await expect(removal.remove(org, privateRef.secretId)).rejects.toMatchObject({ status: 404 })
      expect(await client.listOrganizationSecrets(org, undefined, 10)).toEqual([listed])
      await db.query("UPDATE box SET state='stopped' WHERE id=$1", [boxID])
      await expect(removal.remove(org, shared.id)).rejects.toMatchObject({ status: 409 })
      await db.query("UPDATE box SET state='destroyed' WHERE id=$1", [boxID])
      await client.retireBoxSecrets(org, boxID)
      await expect(removal.remove(org, shared.id)).rejects.toMatchObject({ status: 409 })
      expect(await resolve()).toEqual(sharedRef)
      await db.query("DELETE FROM box WHERE id='B'")
      await removal.remove(org, shared.id)
      await expect(resolve()).rejects.toMatchObject({ status: 404 })
      expect(await client.listOrganizationSecrets(org, undefined, 2)).toEqual([])
      const replacement = await client.createOrganizationSecret(org, 'test', secret)
      expect(replacement.id).not.toBe(shared.id)
      await removal.remove(org, shared.id)
      expect(await client.listOrganizationSecrets(org, undefined, 2)).toEqual([{ ...replacement, ...policy }])
      await removal.remove(org, replacement.id)
    })

    it('protects every Box until its actual destruction and keeps repeat deletion scoped to its owner', async () => {
      const [first] = await bind(db.manager, 'started', id.toUpperCase())
      await bind(db.manager, 'stopped')
      for (const state of ['started', 'stopped', 'destroying', 'error']) {
        await db.query('UPDATE box SET state=$1 WHERE id=$2', [state, first.id])
        await expect(service.remove(org, id)).rejects.toMatchObject({ status: 409 })
      }
      // A disappeared, B is still stopped and retains the ID for restart.
      await db.query('DELETE FROM box WHERE id=$1', [first.id])
      await expect(service.remove(org, id)).rejects.toMatchObject({ status: 409 })
      expect(store.deleteOrganizationSecret).not.toHaveBeenCalled()
      await db.query("UPDATE box SET state='destroyed'")
      await service.remove(org, id)
      await service.remove(org, id)
      expect(store.deleteOrganizationSecret.mock.calls).toEqual([[org, id]])
      store.checkOrganizationSecret.mockRejectedValueOnce(new NotFoundException('Secret not found'))
      await expect(service.remove(foreign, id)).rejects.toMatchObject({ status: 404 })
      expect(store.checkOrganizationSecret).toHaveBeenLastCalledWith(foreign, id)
    })

    it('checks ownership before considering any reference to a private or unknown ID', async () => {
      await bind(db.manager)
      store.checkOrganizationSecret.mockRejectedValue(new NotFoundException('Secret not found'))
      await expect(service.remove(org, id)).rejects.toMatchObject({ status: 404 })
      expect(await db.query('SELECT * FROM org_secret_retirement')).toHaveLength(0)
      expect(store.deleteOrganizationSecret).not.toHaveBeenCalled()
    })

    it('waits for a Box publication that already holds the binding lock', async () => {
      const tx = db.createQueryRunner()
      await tx.startTransaction()
      let deletion: Promise<void>
      try {
        await bind(tx.manager)
        deletion = service.remove(org, id)
        const [lock] = await tx.query(
          "SELECT classid, objid FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='advisory'",
        )
        // Observe the real DELETE transaction waiting before making the Box visible.
        const deadline = Date.now() + 4000
        for (;;) {
          const [row] = await db.query(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND classid=$1 AND objid=$2 AND NOT granted) AS waiting",
            [lock.classid, lock.objid],
          )
          if (row.waiting) break
          if (Date.now() >= deadline) throw new Error('delete did not wait for the pending Box')
          await new Promise((resolve) => setTimeout(resolve, 10))
        }
        await tx.commitTransaction()
        await expect(deletion).rejects.toMatchObject({ status: 409 })
      } finally {
        if (tx.isTransactionActive) await tx.rollbackTransaction()
        await tx.release()
      }
      expect(store.deleteOrganizationSecret).not.toHaveBeenCalled()
    })

    it('rejects a Box writer whose transaction snapshot predates the committed deletion', async () => {
      await db.transaction(async (manager) => {
        const [snapshot] = await manager.query(`SELECT current_setting('transaction_isolation') AS isolation,
        count(*)::int AS markers FROM org_secret_retirement`)
        expect(snapshot).toEqual({ isolation, markers: 0 })
        await service.remove(org, id)
        await expect(bind(manager)).rejects.toMatchObject({ code: 'BS001' })
      })
      expect(await db.query('SELECT id FROM box')).toEqual([])
    })

    it('allows concurrent Boxes to publish the same two IDs in opposite orders', async () => {
      const other = randomUUID()
      const insert = (ids: string[]) =>
        db.query('INSERT INTO box VALUES ($1,$2,$3,$4)', [
          randomUUID(),
          org,
          'started',
          JSON.stringify(ids.map((secretId) => ({ secretId }))),
        ])
      await Promise.all([insert([id, other]), insert([other, id])])
      expect(await db.query('SELECT id FROM box')).toHaveLength(2)
      expect(await db.query('SELECT secret_id FROM org_secret_retirement')).toHaveLength(0)
      await expect(service.remove(org, id)).rejects.toMatchObject({ status: 409 })
      await expect(service.remove(org, other)).rejects.toMatchObject({ status: 409 })
    })

    it('blocks a stale binding before and after deletion, and accepts a replacement ID', async () => {
      let entered: () => void
      let release: () => void
      const checked = new Promise<void>((resolve) => {
        entered = resolve
      })
      const resume = new Promise<void>((resolve) => {
        release = resolve
      })
      store.checkOrganizationSecret.mockImplementationOnce(async () => {
        entered()
        await resume
      })
      const deletion = service.remove(org, id)
      try {
        await checked
        await expect(bind(db.manager)).rejects.toMatchObject({ code: 'BS001' })
      } finally {
        release()
        await deletion
      }
      await expect(bind(db.manager)).rejects.toMatchObject({ code: 'BS001' })
      await bind(db.manager, 'started', randomUUID())
      expect(await db.query('SELECT id FROM box')).toHaveLength(1)
    })

    it('recovers after a lost deletion response and confirms a client retry without deleting twice more', async () => {
      store.deleteOrganizationSecret
        .mockRejectedValueOnce(new ServiceUnavailableException())
        .mockRejectedValueOnce(new ServiceUnavailableException())
      await expect(service.remove(org, id)).rejects.toMatchObject({ status: 503 })
      await expect(bind(db.manager)).rejects.toMatchObject({ code: 'BS001' })
      await service.retry()
      expect(await db.query('SELECT retry_at > now() AS delayed FROM org_secret_retirement')).toEqual([
        { delayed: true },
      ])
      await service.retry()
      expect(store.deleteOrganizationSecret).toHaveBeenCalledTimes(2)
      await db.query('UPDATE org_secret_retirement SET retry_at=now()')
      await service.retry()
      await service.remove(org, id)
      expect(store.deleteOrganizationSecret.mock.calls).toEqual([
        [org, id],
        [org, id],
        [org, id],
      ])
      expect(store.checkOrganizationSecret).toHaveBeenCalledTimes(1)
    })
  },
)
