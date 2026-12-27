import { IndexDatabase } from '../../../test/index-database'
import { randomBytes, randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { ExtendOutboundProxyRuntimeState1795153000000 } from '../../migrations/pre-deploy/1795153000000-extend-outbound-proxy-runtime-state-migration'
import { AddProxyReferenceIntent1797379200000 } from '../../migrations/pre-deploy/1797379200000-add-proxy-reference-intent-migration'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { proxyCreate, proxyPatch } from './proxy-registration.input'
import { ProxyRegistryStore } from './proxy-registry.store'

const describeWithDb = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const schema = `proxy_registry_${process.pid}_${randomUUID().replaceAll('-', '')}`
const org = randomUUID()
const otherOrg = randomUUID()
const owner = {
  organizationId: org,
  boxId: 'box-one',
  runnerId: 'runner-one',
  runtimeEpoch: 'epoch-one',
  attemptId: 'attempt-one',
}
const credential = { username: 'test-user', password: 'test-password-not-a-log-field' }
const registration = { name: 'build-egress', url: 'HTTPS://PROXY.EXAMPLE.COM:443/', credential }
const keyA = randomBytes(32).toString('base64')
const keyB = randomBytes(32).toString('base64')

describeWithDb('outbound proxy registry (PostgreSQL)', () => {
  let db: DataSource
  let store: ProxyRegistryStore
  let cipher: ProxyCredentialCipher

  beforeAll(async () => {
    await indexDb.create(['127.0.0.1', 'localhost'])
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT ?? 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: indexDb.name,
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await db.query('CREATE TABLE checkpoint ("organizationId" uuid, environment jsonb)')
    await db.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL, "runnerId" varchar)')
    await db.query('INSERT INTO organization VALUES ($1), ($2)', [org, otherOrg])
    await db.query('INSERT INTO box VALUES ($1, $2, $3)', [owner.boxId, org, owner.runnerId])
    const migration = db.createQueryRunner()
    try {
      await new IndexBoxOrganizationForProxy1795000000000().up(migration)
      await new AddOutboundProxyRegistry1795000001000().up(migration)
    } finally {
      await migration.release()
    }
  })

  afterAll(async () => {
    if (!db?.isInitialized) return
    try {
      await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    } finally {
      await db.destroy()
    }
  })

  beforeEach(async () => {
    await db.query('TRUNCATE checkpoint, outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    cipher = new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB }))
    store = new ProxyRegistryStore(db, cipher)
    await new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA }))).onModuleInit()
  })

  it('uses one active writer when two replicas initialize a fresh registry', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    const replica = () => new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await Promise.all([replica().onModuleInit(), replica().onModuleInit()])
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'a' }])
    await expect(replica().create(org, proxyCreate(registration))).resolves.toMatchObject({
      credential_configured: true,
    })
  })

  it.each(['passwordless registration', 'checkpoint'])(
    'refuses to seed a missing writer over a retained %s',
    async (kind) => {
      await store.create(org, proxyCreate({ name: registration.name, url: registration.url }))
      if (kind === 'checkpoint') {
        const [entry] = await db.query('SELECT id FROM outbound_proxy_registration WHERE organization_id = $1', [org])
        await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [
          org,
          { outboundProxy: { registrationId: entry.id, revision: 1 } },
        ])
        await db.query('TRUNCATE outbound_proxy_registration CASCADE')
      }
      await db.query('UPDATE outbound_proxy_key_selector SET key_id = NULL')
      await db.query('DELETE FROM outbound_proxy_key')
      const replica = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
      await expect(replica.onModuleInit()).rejects.toMatchObject({ status: 503 })
      expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
      expect(await db.query('SELECT id FROM outbound_proxy_key')).toEqual([])
    },
  )

  it('rejects an ambiguous fresh ring without selecting a key', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    await expect(store.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
  })

  it('does not accept registry requests without keys', async () => {
    const inactive = new ProxyRegistryStore(db, new ProxyCredentialCipher(undefined))
    await inactive.onModuleInit()
    await expect(inactive.list(org)).rejects.toMatchObject({ status: 503 })
  })

  it.each(['a', '\\u0061'])('rejects duplicate decoded key IDs (%s)', (name) => {
    const ring = `{"a":"${keyA}","${name}":"${keyB}"}`
    expect(() => new ProxyCredentialCipher(ring)).toThrow('Invalid outbound proxy key ring configuration')
  })

  it.each(['', '{}', '[]', 'null', 'bad-json'])('rejects invalid explicit keyring %j', (raw) => {
    expect(() => new ProxyCredentialCipher(raw)).toThrow('Invalid outbound proxy key ring configuration')
  })

  async function create() {
    return store.create(org, proxyCreate(registration))
  }

  it('allows runtime rollback after an unreferenced replacement but protects the populated registry', async () => {
    const runtime = new ExtendOutboundProxyRuntimeState1795153000000()
    const intent = new AddProxyReferenceIntent1797379200000()
    const tx = db.createQueryRunner()
    try {
      await runtime.up(tx)
      await intent.up(tx)
      await create()
      await store.update(org, registration.name, { credential: null })
      await tx.startTransaction()
      await intent.down(tx)
      await runtime.down(tx)
      await tx.commitTransaction()
      await expect(store.get(org, registration.name)).resolves.toMatchObject({ credential_configured: false })
      await tx.startTransaction()
      await expect(new AddOutboundProxyRegistry1795000001000().down(tx)).rejects.toMatchObject({ code: '55000' })
    } finally {
      if (tx.isTransactionActive) await tx.rollbackTransaction()
      await tx.release()
    }
  })

  it('returns only redacted metadata and scopes all operations to the organization', async () => {
    const created = await create()
    expect(created).toEqual({
      registration_id: expect.any(String),
      name: registration.name,
      url: 'https://proxy.example.com',
      credential_configured: true,
    })
    expect(await store.list(org)).toEqual([created])
    expect(await store.get(org, registration.name)).toEqual(created)
    expect(await store.list(otherOrg)).toEqual([])
    await expect(store.get(otherOrg, registration.name)).rejects.toMatchObject({ status: 404 })
    await expect(store.update(otherOrg, registration.name, { credential: null })).rejects.toMatchObject({ status: 404 })
    await expect(store.remove(otherOrg, registration.name)).rejects.toMatchObject({ status: 404 })
    await expect(
      store.reserveReference({ ...owner, organizationId: otherOrg }, registration.name),
    ).rejects.toMatchObject({ status: 404 })
    await expect(create()).rejects.toMatchObject({ status: 409, message: 'Proxy name already exists' })
    await store.create(otherOrg, proxyCreate({ ...registration, credential: null }))
    await store.remove(org, registration.name)
    expect(await store.list(org)).toEqual([])
    expect(await store.list(otherOrg)).toHaveLength(1)
  })

  it('keeps credential omission, explicit clear and new endpoints distinct', async () => {
    await create()
    const [original] = await db.query('SELECT envelope FROM outbound_proxy_revision')
    const second = await store.update(org, registration.name, proxyPatch({ url: 'https://proxy.example.com' }))
    expect(second).toMatchObject({ credential_configured: true })
    const rows = await db.query('SELECT envelope FROM outbound_proxy_revision')
    expect(rows).toHaveLength(1)
    expect(rows[0].envelope.nonce).not.toEqual(original.envelope.nonce)
    expect(JSON.stringify(rows)).not.toContain(credential.password)
    expect(JSON.stringify(rows)).not.toContain(credential.username)
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'socks5://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 409 })
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'socks5://new.example.com', credential: null })),
    ).resolves.toMatchObject({ credential_configured: false, url: 'socks5://new.example.com' })
    expect(await db.query('SELECT envelope FROM outbound_proxy_revision')).toEqual([{ envelope: null }])
  })

  it('refuses tampered or wrong-context envelopes without exposing the credential', async () => {
    await create()
    const wrongKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyB })))
    await expect(wrongKey.update(org, registration.name, { url: 'https://proxy.example.com' })).rejects.toMatchObject({
      status: 503,
      message: 'Proxy credential unavailable',
    })
    await db.query("UPDATE outbound_proxy_revision SET url = 'https://other.example.com' WHERE revision = 1")
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'https://other.example.com' })),
    ).rejects.toMatchObject({ status: 503, message: 'Proxy credential unavailable' })
    expect(await store.get(org, registration.name)).not.toHaveProperty('revision')
    await db.query(
      "UPDATE outbound_proxy_revision SET url = 'https://proxy.example.com', envelope = jsonb_set(envelope, '{tag}', to_jsonb($1::text))",
      [Buffer.alloc(16).toString('base64')],
    )
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'https://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 503 })
    await expect(
      store.update(org, registration.name, { ...(await store.get(org, registration.name)), credential }),
    ).resolves.toMatchObject({ credential_configured: true })
  })

  it('keeps the applied reference when an update is accepted and protects both reference kinds', async () => {
    await create()
    const pin = await store.reserveReference(owner, registration.name)
    expect(await store.reserveReference(owner, registration.name)).toEqual(pin)
    await expect(
      store.reserveReference({ ...owner, runtimeEpoch: 'changed-epoch' }, registration.name),
    ).rejects.toMatchObject({ status: 409 })
    expect(await store.update(org, registration.name, { credential: null })).toMatchObject({
      credential_configured: false,
    })
    expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    expect(await db.query('SELECT rollout_pending FROM outbound_proxy_registration')).toEqual([
      { rollout_pending: false },
    ])
    for (const kind of ['pending', 'committed']) {
      await db.query('UPDATE outbound_proxy_reference SET kind = $1', [kind])
      await expect(store.remove(org, registration.name)).rejects.toMatchObject({ status: 409 })
      await expect(db.query('DELETE FROM box WHERE id = $1', [owner.boxId])).rejects.toMatchObject({ code: '23503' })
    }
    await db.query('DELETE FROM outbound_proxy_reference')
    expect(await db.query('SELECT revision FROM outbound_proxy_revision')).toEqual([{ revision: 1 }])
    await store.remove(org, registration.name)
  })

  it('keeps archive ownership after the source releases its last reference', async () => {
    const created = await create()
    await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [
      org,
      { outboundProxy: { registrationId: created.registration_id } },
    ])
    await store.update(org, registration.name, { credential: null })
    await expect(store.remove(org, registration.name)).rejects.toMatchObject({ status: 409 })
    await db.query('DELETE FROM checkpoint')
    await store.remove(org, registration.name)
  })

  it('does not change the configuration pinned by a historical checkpoint', async () => {
    const created = await create()
    await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [
      org,
      { outboundProxy: { registrationId: created.registration_id, revision: 1 } },
    ])
    await expect(store.update(org, registration.name, { credential: null })).rejects.toMatchObject({ status: 409 })
    expect(await store.get(org, registration.name)).toEqual(created)
  })

  it('preserves the selected writer after deleting the last registration', async () => {
    await create()
    await store.remove(org, registration.name)
    const next = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(next.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await store.activateKey('b', 'a')
    await expect(next.onModuleInit()).resolves.toBeUndefined()
  })

  it('leaves pending rollout and historical rows untouched', async () => {
    await create()
    await db.query('UPDATE outbound_proxy_registration SET rollout_pending = true')
    await expect(store.update(org, registration.name, { credential: null })).rejects.toMatchObject({ status: 409 })
    await db.query('UPDATE outbound_proxy_registration SET rollout_pending = false')
    await db.query(`INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
      SELECT organization_id, id, 2, 'https://retained.example' FROM outbound_proxy_registration`)
    await expect(store.update(org, registration.name, { credential: null })).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT url FROM outbound_proxy_revision')).toHaveLength(2)
  })

  it('allows only one of deletion and reservation to succeed on the same registration', async () => {
    await create()
    const outcomes = await Promise.allSettled([
      store.remove(org, registration.name),
      store.reserveReference(owner, registration.name),
    ])
    expect(outcomes.filter(({ status }) => status === 'fulfilled')).toHaveLength(1)
    if (outcomes[0].status === 'rejected') {
      expect(outcomes[0].reason).toMatchObject({ status: 409 })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    } else {
      expect(outcomes[1]).toMatchObject({ status: 'rejected', reason: { status: 404 } })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([])
    }
  })

  it('re-reads a reservation after an unknown commit reply', async () => {
    const created = await create()
    const createQueryRunner = db.createQueryRunner.bind(db)
    const failure = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const runner = createQueryRunner(mode)
      const commit = runner.commitTransaction.bind(runner)
      runner.commitTransaction = async () => {
        await commit()
        throw new Error('Injected missing commit reply')
      }
      return runner
    })
    try {
      await expect(store.reserveReference(owner, registration.name)).resolves.toEqual({
        ...owner,
        registrationId: created.registration_id,
      })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    } finally {
      failure.mockRestore()
    }
  })

  it('serializes replacements for the same identity and rejects a recycled name', async () => {
    const { registration_id, url } = await create()
    const target = { registration_id, url }
    const seal = jest.spyOn(cipher, 'seal')
    await expect(store.update(org, registration.name, { credential })).rejects.toMatchObject({ status: 400 })
    const results = await Promise.all([
      store.update(org, registration.name, { ...target, credential }),
      store.update(org, registration.name, { ...target, credential: { ...credential, password: 'replacement' } }),
    ])
    expect(results[0]).toEqual(results[1])
    expect(seal).toHaveBeenCalledTimes(2)
    expect(await db.query('SELECT registration_id FROM outbound_proxy_revision')).toEqual([{ registration_id }])
    await store.remove(org, registration.name)
    await store.create(org, proxyCreate({ name: registration.name, url: registration.url }))
    await expect(store.update(org, registration.name, { ...target, credential })).rejects.toMatchObject({
      status: 409,
    })
    expect(seal).toHaveBeenCalledTimes(2)
  })

  it('reads retained keys, reseals the current credential and rejects retiring a needed key', async () => {
    await create()
    await store.reserveReference(owner, registration.name)
    await store.activateKey('b', 'a')
    await expect(store.retireKey('a')).rejects.toMatchObject({ status: 409 })
    const missingKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(missingKey.onModuleInit()).rejects.toMatchObject({ status: 503 })
    await store.reseal(org, registration.name)
    expect(await db.query('SELECT key_id, revision FROM outbound_proxy_revision')).toEqual([
      { key_id: 'b', revision: 1 },
    ])
    expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    await store.retireKey('a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    await expect(missingKey.onModuleInit()).resolves.toBeUndefined()
  })

  it('rejects multiple unseen writer candidates on a running registry without changing the selector', async () => {
    const ring = JSON.stringify({ a: keyA, b: keyB, c: randomBytes(32).toString('base64') })
    const ambiguous = new ProxyRegistryStore(db, new ProxyCredentialCipher(ring))
    await expect(ambiguous.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'a' }])
  })

  it('does not select a historical key when a stale replica repeats activation', async () => {
    await store.activateKey('b', 'a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'b' }])
  })

  it('checks the predecessor on activation and replays the selected candidate exactly once', async () => {
    await store.onModuleInit()
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await expect(store.activateKey('b', 'other')).rejects.toMatchObject({ status: 409 })
    await Promise.all([store.activateKey('b', 'a'), store.activateKey('b', 'a')])
    expect(await store.rotation()).toEqual({ writer: 'b', candidate: null })
    expect(await db.query('SELECT id FROM outbound_proxy_key ORDER BY id')).toEqual([{ id: 'a' }, { id: 'b' }])
  })

  it('replays the pinned API rotation after a lost response without selecting an old writer', async () => {
    const prior = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await prior.create(org, proxyCreate(registration))
    await store.onModuleInit()
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await store.activateKey('b', 'a')
    const replay = new ProxyRegistryStore(db, cipher)
    await replay.activateKey('b', 'a')
    await expect(prior.activateKey('b', 'a')).rejects.toMatchObject({ status: 503 })
    await replay.create(org, proxyCreate({ ...registration, name: 'after-rotation' }))
    expect(await db.query('SELECT key_id FROM outbound_proxy_revision ORDER BY key_id')).toEqual([
      { key_id: 'a' },
      { key_id: 'b' },
    ])
    expect(await replay.rotation()).toEqual({ writer: 'b', candidate: null })
  })

  it('does not bootstrap an uninitialized selector from a rotation command', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    const initial = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await expect(initial.activateKey('a', 'missing')).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
  })

  it('rejects an old reservation when another replica rotates before encryption', async () => {
    const replica = new ProxyRegistryStore(db, cipher)
    const createQueryRunner = db.createQueryRunner.bind(db)
    const pause = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const tx = createQueryRunner(mode)
      const commit = tx.commitTransaction.bind(tx)
      tx.commitTransaction = async () => {
        await commit()
        await replica.activateKey('b', 'a')
      }
      return tx
    })
    try {
      await expect(create()).rejects.toMatchObject({ status: 409 })
    } finally {
      pause.mockRestore()
    }
    expect(await db.query('SELECT revision FROM outbound_proxy_revision')).toEqual([])
    await create()
    expect(await db.query('SELECT key_id FROM outbound_proxy_revision')).toEqual([{ key_id: 'b' }])
  })

  it('charges the final use without sealing when the name is recycled after reservation', async () => {
    const input = proxyCreate({ name: registration.name, url: registration.url })
    const { registration_id, url } = await store.create(org, input)
    await db.query('UPDATE outbound_proxy_key SET uses = 4294967295')
    const seal = jest.spyOn(cipher, 'seal')
    const runner = db.createQueryRunner.bind(db)
    const hook = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const tx = runner(mode)
      const commit = tx.commitTransaction.bind(tx)
      tx.commitTransaction = async () => {
        await commit()
        await store.remove(org, registration.name)
        await store.create(org, { ...input, url: 'https://other.example.com' })
      }
      return tx
    })
    try {
      await expect(store.update(org, registration.name, { credential, registration_id, url })).rejects.toMatchObject({
        status: 409,
      })
      expect(await db.query('SELECT uses FROM outbound_proxy_key')).toEqual([{ uses: '4294967296' }])
      expect(await db.query('SELECT current_revision, rollout_pending FROM outbound_proxy_registration')).toEqual([
        { current_revision: 1, rollout_pending: false },
      ])
      const current = await store.get(org, registration.name)
      expect(current.registration_id).not.toBe(registration_id)
      await expect(store.update(org, registration.name, { ...current, credential })).rejects.toMatchObject({
        status: 503,
      })
      expect(seal).not.toHaveBeenCalled()
      await store.activateKey('b', 'a')
      await expect(store.update(org, registration.name, { ...current, credential })).resolves.toMatchObject({
        credential_configured: true,
      })
      expect(seal).toHaveBeenCalledTimes(1)
    } finally {
      hook.mockRestore()
      seal.mockRestore()
    }
  })

  it('rejects duplicate key bytes within a ring and retains the historical ID after retirement', async () => {
    expect(() => new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyA }))).toThrow(
      'Invalid outbound proxy key ring',
    )
    await store.activateKey('b', 'a')
    await store.retireKey('a')
    const reduced = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await reduced.onModuleInit()
    expect(await reduced.rotation()).toEqual({ writer: 'b', candidate: null })
    // A retired ID is still known. A retired secret's bytes are not, so rotate
    // with fresh material even after removing the old ID from configuration.
    expect(await store.rotation()).toEqual({ writer: 'b', candidate: null })
    const invalidProvisioning = new ProxyRegistryStore(
      db,
      new ProxyCredentialCipher(JSON.stringify({ b: keyB, c: keyA })),
    )
    expect(await invalidProvisioning.rotation()).toEqual({ writer: 'b', candidate: 'c' })
  })

  it('charges a key use on failed registry writes and refuses encryption at the cap', async () => {
    await create()
    await expect(create()).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT uses::integer FROM outbound_proxy_key')).toEqual([{ uses: 2 }])
    await db.query('UPDATE outbound_proxy_key SET uses = 4294967296')
    const restarted = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB })))
    await restarted.onModuleInit()
    expect(await restarted.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    const [saved] = await db.query(
      'SELECT envelope, organization_id AS "organizationId", registration_id AS id, revision, url FROM outbound_proxy_revision',
    )
    expect(cipher.open(saved.envelope, saved)).toEqual(credential)
    await expect(store.create(org, proxyCreate({ ...registration, name: 'second' }))).rejects.toMatchObject({
      status: 503,
    })
    expect(await store.list(org)).toHaveLength(1)
    await expect(store.update(org, registration.name, { credential: null })).resolves.toMatchObject({
      credential_configured: false,
    })
    await restarted.activateKey('b', 'a')
    await expect(
      restarted.update(org, registration.name, { ...(await restarted.get(org, registration.name)), credential }),
    ).resolves.toMatchObject({
      credential_configured: true,
    })
  })

  afterAll(() => indexDb.drop())
})
