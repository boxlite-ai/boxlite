import { IndexDatabase } from '../../../test/index-database'
import { randomBytes, randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { createProxyPrerequisites } from '../../../test/proxy-schema'
import { CreateOrganizationProxies1798416000000 } from '../../migrations/pre-deploy/1798416000000-create-organization-proxies-migration'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { proxyCreate, proxyPatch } from './proxy-registration.input'
import { ProxyRegistryStore } from './proxy-registry.store'

const describeWithDb = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const org = randomUUID()
const otherOrg = randomUUID()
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
      migrations: [CreateOrganizationProxies1798416000000],
    }).initialize()
    await createProxyPrerequisites(db)
    await db.query('INSERT INTO organization VALUES ($1), ($2)', [org, otherOrg])
    await db.runMigrations()
  })

  afterAll(async () => {
    try {
      if (db?.isInitialized) await db.destroy()
    } finally {
      await indexDb.drop()
    }
  })

  beforeEach(async () => {
    await db.query('TRUNCATE checkpoint, outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO box (id,"organizationId") VALUES ($1,$2)', ['box-one', org])
    cipher = new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB }))
    store = new ProxyRegistryStore(db, cipher)
    await new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA }))).onModuleInit()
  })

  it('uses one active writer when two replicas initialize a fresh registry', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    const replica = () => new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await Promise.all([replica().onModuleInit(), replica().onModuleInit()])
    expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([{ key_id: 'a' }])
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
        await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [org, { outboundProxy: { registrationId: entry.id } }])
        await db.query('TRUNCATE outbound_proxy_registration CASCADE')
      }
      await db.query('DELETE FROM outbound_proxy_key')
      const replica = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
      await expect(replica.onModuleInit()).rejects.toMatchObject({ status: 503 })
      expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([])
      expect(await db.query('SELECT id FROM outbound_proxy_key')).toEqual([])
    },
  )

  it('rejects an ambiguous fresh ring without selecting a key', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await expect(store.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([])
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

  it.each(['delete', 'clear', 'edit URL', 'replace credential'])(
    'rejects a stale %s after a name is reused, before sealing or writing',
    async (operation) => {
      const { name, registration_id, url } = await create()
      await store.remove(org, name, registration_id)
      const current = await create()
      const read = () => db.query('SELECT xmin::text, id, url, envelope FROM outbound_proxy_registration')
      const before = await read()
      const seal = jest.spyOn(cipher, 'seal')
      const patch =
        operation === 'clear' ? { credential: null } : operation === 'edit URL' ? { url } : { url, credential }
      const stale =
        operation === 'delete'
          ? store.remove(org, name, registration_id)
          : store.update(org, name, { registration_id, ...patch })
      await expect(stale).rejects.toMatchObject({ status: 409 })
      expect(seal).not.toHaveBeenCalled()
      expect(await read()).toEqual(before)
      await expect(
        store.update(org, name, { registration_id: current.registration_id, credential: null }),
      ).resolves.toMatchObject({ registration_id: current.registration_id, credential_configured: false })
    },
  )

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
    await expect(
      store.update(otherOrg, registration.name, { registration_id: created.registration_id, credential: null }),
    ).rejects.toMatchObject({ status: 404 })
    await expect(store.remove(otherOrg, registration.name, created.registration_id)).rejects.toMatchObject({
      status: 404,
    })
    await expect(create()).rejects.toMatchObject({ status: 409, message: 'Proxy name already exists' })
    await store.create(otherOrg, proxyCreate({ ...registration, credential: null }))
    await store.remove(org, registration.name, created.registration_id)
    expect(await store.list(org)).toEqual([])
    expect(await store.list(otherOrg)).toHaveLength(1)
  })

  it('keeps credential omission, explicit clear and new endpoints distinct', async () => {
    const { registration_id } = await create()
    const [original] = await db.query('SELECT envelope FROM outbound_proxy_registration')
    const second = await store.update(
      org,
      registration.name,
      proxyPatch({ registration_id, url: 'https://proxy.example.com' }),
    )
    expect(second).toMatchObject({ credential_configured: true })
    const rows = await db.query('SELECT envelope FROM outbound_proxy_registration')
    expect(rows).toHaveLength(1)
    expect(rows[0].envelope.nonce).not.toEqual(original.envelope.nonce)
    expect(JSON.stringify(rows)).not.toContain(credential.password)
    expect(JSON.stringify(rows)).not.toContain(credential.username)
    await expect(
      store.update(org, registration.name, proxyPatch({ registration_id, url: 'socks5://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 409 })
    await expect(
      store.update(
        org,
        registration.name,
        proxyPatch({ registration_id, url: 'socks5://new.example.com', credential: null }),
      ),
    ).resolves.toMatchObject({ credential_configured: false, url: 'socks5://new.example.com' })
    expect(await db.query('SELECT envelope FROM outbound_proxy_registration')).toEqual([{ envelope: null }])
  })

  it('refuses tampered or wrong-context envelopes without exposing the credential', async () => {
    const { registration_id } = await create()
    const wrongKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyB })))
    await expect(
      wrongKey.update(org, registration.name, { registration_id, url: 'https://proxy.example.com' }),
    ).rejects.toMatchObject({
      status: 503,
      message: 'Proxy credential unavailable',
    })
    await db.query("UPDATE outbound_proxy_registration SET url = 'https://other.example.com'")
    await expect(
      store.update(org, registration.name, proxyPatch({ registration_id, url: 'https://other.example.com' })),
    ).rejects.toMatchObject({ status: 503, message: 'Proxy credential unavailable' })
    expect(await store.get(org, registration.name)).not.toHaveProperty('revision')
    await db.query(
      "UPDATE outbound_proxy_registration SET url = 'https://proxy.example.com', envelope = jsonb_set(envelope, '{tag}', to_jsonb($1::text))",
      [Buffer.alloc(16).toString('base64')],
    )
    await expect(
      store.update(org, registration.name, proxyPatch({ registration_id, url: 'https://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 503 })
    await expect(
      store.update(org, registration.name, { ...(await store.get(org, registration.name)), credential }),
    ).resolves.toMatchObject({ credential_configured: true })
  })

  it('enforces Box ownership and rejects orphan UDP and deletion while bound', async () => {
    const local = await create()
    const foreign = await store.create(otherOrg, proxyCreate(registration))
    const bind = (id: string | null, udp: boolean) =>
      db.query('UPDATE box SET "outboundProxyId" = $1, "outboundProxyUdp" = $2', [id, udp])
    await expect(bind(null, true)).rejects.toMatchObject({ code: '23514' })
    await expect(bind(foreign.registration_id, false)).rejects.toMatchObject({ code: '23503' })
    await bind(local.registration_id, true)
    await expect(store.remove(org, registration.name, local.registration_id)).rejects.toMatchObject({ status: 409 })
    await bind(null, false)
    await store.remove(org, registration.name, local.registration_id)
  })

  it('keeps archive ownership after the source releases its last reference', async () => {
    const created = await create()
    await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [
      org,
      { outboundProxy: { registrationId: created.registration_id } },
    ])
    await store.update(org, registration.name, { registration_id: created.registration_id, credential: null })
    await expect(store.remove(org, registration.name, created.registration_id)).rejects.toMatchObject({ status: 409 })
    await db.query('DELETE FROM checkpoint')
    await store.remove(org, registration.name, created.registration_id)
  })

  it('preserves the selected writer after deleting the last registration', async () => {
    const { registration_id } = await create()
    await store.remove(org, registration.name, registration_id)
    const next = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(next.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await store.activateKey('b', 'a')
    await expect(next.onModuleInit()).resolves.toBeUndefined()
  })

  // Pause a real transaction after its write. Confirm the competing backend
  // actually waits on this connection before allowing the first commit.
  async function overlap(first: () => Promise<unknown>, second: () => Promise<unknown>) {
    const runner = db.createQueryRunner.bind(db)
    let competing: Promise<PromiseSettledResult<unknown>[]> | undefined
    let blocked = false
    const hook = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const tx = runner(mode)
      const commit = tx.commitTransaction.bind(tx)
      tx.commitTransaction = async () => {
        competing = Promise.allSettled([second()])
        const until = Date.now() + 2500
        while (Date.now() < until) {
          const [waiting] = await tx.query(`
            SELECT 1 FROM pg_locks WHERE NOT granted
              AND pg_backend_pid() = ANY(pg_blocking_pids(pid)) LIMIT 1
          `)
          if (waiting) {
            blocked = true
            break
          }
          await new Promise((resolve) => setTimeout(resolve, 10))
        }
        await commit()
      }
      return tx
    })
    try {
      await first()
    } finally {
      hook.mockRestore()
      await competing
    }
    expect(blocked).toBe(true)
    expect(await competing).toEqual([expect.objectContaining({ status: 'fulfilled' })])
  }

  it.each(['a', 'b'])('commits complete endpoint and login pairs when %s wins the first lock', async (first) => {
    const { registration_id } = await create()
    const replace = (label: string) =>
      store.update(org, registration.name, {
        registration_id,
        url: 'https://' + label + '.example.com',
        credential: { ...credential, password: label },
      })
    const last = first === 'a' ? 'b' : 'a'
    await overlap(
      () => replace(first),
      () => replace(last),
    )
    const [row] = await db.query('SELECT id, url, envelope FROM outbound_proxy_registration')
    expect(row.id).toBe(registration_id)
    expect(row.url).toBe('https://' + last + '.example.com')
    expect(cipher.open(row.envelope, { organizationId: org, id: row.id, url: row.url })).toEqual({
      ...credential,
      password: last,
    })
  })

  it('drains an in-flight credential save before switching writers', async () => {
    await overlap(create, () => store.activateKey('b', 'a'))
    await store.create(org, proxyCreate({ ...registration, name: 'second' }))
    expect(await db.query('SELECT key_id FROM outbound_proxy_registration ORDER BY name')).toEqual([
      { key_id: 'a' },
      { key_id: 'b' },
    ])
    await expect(store.retireKey('b')).rejects.toMatchObject({ status: 409 })
    await expect(store.retireKey('a')).rejects.toMatchObject({ status: 409 })
  })

  it('uses the new writer once when a save waits for the switch to commit', async () => {
    const seal = jest.spyOn(cipher, 'seal')
    await overlap(() => store.activateKey('b', 'a'), create)
    expect(seal).toHaveBeenCalledTimes(1)
    expect(await db.query('SELECT key_id FROM outbound_proxy_registration')).toEqual([{ key_id: 'b' }])
  })

  async function prepareSecondRotation() {
    const entry = await create()
    await store.activateKey('b', 'a')
    // C can join the ring only once B is known to the database.
    const ring = JSON.stringify({ a: keyA, b: keyB, c: randomBytes(32).toString('base64') })
    const currentCipher = new ProxyCredentialCipher(ring)
    const current = new ProxyRegistryStore(db, currentCipher)
    await current.onModuleInit()
    return { entry, current, currentCipher }
  }

  it.each([
    ['update', 'save', 'b'],
    ['update', 'switch', 'c'],
    ['reseal', 'save', 'b'],
    ['reseal', 'switch', 'c'],
  ])('serializes %s with the second rotation when %s locks first (writer %s)', async (operation, first, writer) => {
    const { entry, current, currentCipher } = await prepareSecondRotation()
    const { registration_id, url, name } = entry
    const replacement = { ...credential, password: 'replacement' }
    const seal = jest.spyOn(currentCipher, 'seal')
    const rotate = () => current.activateKey('c', 'b')
    const save = () =>
      operation === 'update'
        ? current.update(org, name, { registration_id, url, credential: replacement })
        : current.reseal(org, name)
    if (first === 'save') await overlap(save, rotate)
    else await overlap(rotate, save)

    expect(seal).toHaveBeenCalledTimes(1)
    expect(await db.query('SELECT id, active FROM outbound_proxy_key ORDER BY id')).toEqual([
      { id: 'a', active: false },
      { id: 'b', active: false },
      { id: 'c', active: true },
    ])
    const [row] = await db.query('SELECT id, key_id, envelope FROM outbound_proxy_registration')
    expect(row.id).toBe(registration_id)
    expect(row.key_id).toBe(writer)
    expect(currentCipher.open(row.envelope, { organizationId: org, id: registration_id, url })).toEqual(
      operation === 'update' ? replacement : credential,
    )
  })

  it('leaves the registration untouched on a stale replica and accepts a retry with the current ring', async () => {
    const { entry, current, currentCipher } = await prepareSecondRotation()
    const { registration_id, url, name } = entry
    const patch = { registration_id, url, credential: { ...credential, password: 'replacement' } }
    await current.activateKey('c', 'b')
    const read = () => db.query('SELECT xmin::text, id, key_id, envelope FROM outbound_proxy_registration')
    const before = await read()
    await expect(store.update(org, name, patch)).rejects.toMatchObject({ status: 503 })
    expect(await read()).toEqual(before)

    await current.update(org, name, patch)
    const [row] = await read()
    expect(row.id).toBe(registration_id)
    expect(row.key_id).toBe('c')
    expect(currentCipher.open(row.envelope, { organizationId: org, id: registration_id, url })).toEqual(
      patch.credential,
    )
  })

  it('keeps paused replicas readable after draining an in-flight save', async () => {
    await overlap(create, () => db.query('UPDATE outbound_proxy_key SET active = false WHERE active'))
    const replica = new ProxyRegistryStore(db, cipher)
    await replica.onModuleInit()
    const saved = await replica.get(org, registration.name)
    const seal = jest.spyOn(cipher, 'seal')
    for (const instance of [store, replica]) {
      await expect(instance.create(org, proxyCreate({ ...registration, name: 'next' }))).rejects.toMatchObject({
        status: 503,
      })
      await expect(
        instance.update(org, saved.name, { registration_id: saved.registration_id, url: saved.url, credential }),
      ).rejects.toMatchObject({ status: 503 })
      await expect(instance.reseal(org, saved.name)).rejects.toMatchObject({ status: 503 })
    }
    expect(seal).not.toHaveBeenCalled()
    expect(await replica.list(org)).toEqual([saved])
    await expect(replica.activateKey('b', 'other')).rejects.toMatchObject({ status: 409 })
    await replica.activateKey('b', 'a')
    expect(await store.rotation()).toEqual({ writer: 'b', candidate: null })
  })

  it('resumes only from the unique unretired predecessor after rotation', async () => {
    await store.activateKey('b', 'a')
    await db.query('UPDATE outbound_proxy_key SET active = false WHERE active')
    const next = new ProxyRegistryStore(
      db,
      new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB, c: randomBytes(32).toString('base64') })),
    )
    await next.onModuleInit()
    for (const id of ['a', 'b']) {
      await expect(next.activateKey('c', id)).rejects.toMatchObject({ status: 409 })
    }
    await next.retireKey('a')
    await expect(next.activateKey('c', 'a')).rejects.toMatchObject({ status: 409 })
    const other = new ProxyRegistryStore(
      db,
      new ProxyCredentialCipher(JSON.stringify({ b: keyB, d: randomBytes(32).toString('base64') })),
    )
    const results = await Promise.allSettled([next.activateKey('c', 'b'), other.activateKey('d', 'b')])
    expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
    expect(await db.query('SELECT id FROM outbound_proxy_key WHERE active')).toEqual([
      { id: expect.stringMatching(/^[cd]$/) },
    ])
  })

  it('stops after one fresh lookup if the writer stays absent', async () => {
    await db.query('UPDATE outbound_proxy_key SET active = false')
    const sql = jest.spyOn(db.logger, 'logQuery')
    const seal = jest.spyOn(cipher, 'seal')
    try {
      await expect(create()).rejects.toMatchObject({ status: 503 })
      const readCount = sql.mock.calls.filter(([query]) =>
        query.includes('FROM outbound_proxy_key WHERE active'),
      ).length
      expect(readCount).toBe(2)
      expect(seal).not.toHaveBeenCalled()
      expect(await db.query('SELECT id FROM outbound_proxy_registration')).toEqual([])
    } finally {
      sql.mockRestore()
    }
  })

  it('does not consult the writer for passwordless edits or credential removal', async () => {
    const { registration_id } = await create()
    const sql = jest.spyOn(db.logger, 'logQuery')
    try {
      await store.update(org, registration.name, { registration_id, credential: null })
      await store.update(org, registration.name, { registration_id, url: 'https://other.example.com' })
      await store.create(org, proxyCreate({ name: 'second', url: registration.url }))
      await store.list(org)
      expect(sql.mock.calls.map(([query]) => query).filter((query) => query.includes('outbound_proxy_key'))).toEqual([])
    } finally {
      sql.mockRestore()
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
    expect(await db.query('SELECT id AS registration_id FROM outbound_proxy_registration')).toEqual([
      { registration_id },
    ])
    await store.remove(org, registration.name, registration_id)
    await store.create(org, proxyCreate({ name: registration.name, url: registration.url }))
    await expect(store.update(org, registration.name, { ...target, credential })).rejects.toMatchObject({
      status: 409,
    })
    expect(seal).toHaveBeenCalledTimes(2)
  })

  it('reads retained keys, reseals the current credential and rejects retiring a needed key', async () => {
    const entry = await create()
    await db.query('UPDATE box SET "outboundProxyId" = $1', [entry.registration_id])
    await store.activateKey('b', 'a')
    await expect(store.retireKey('a')).rejects.toMatchObject({ status: 409 })
    const missingKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(missingKey.onModuleInit()).rejects.toMatchObject({ status: 503 })
    await store.reseal(org, registration.name)
    expect(await db.query('SELECT key_id FROM outbound_proxy_registration')).toEqual([{ key_id: 'b' }])
    expect(await db.query('SELECT "outboundProxyId" FROM box')).toEqual([{ outboundProxyId: entry.registration_id }])
    await store.retireKey('a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    await expect(missingKey.onModuleInit()).resolves.toBeUndefined()
  })

  it('rejects multiple unseen writer candidates on a running registry without changing the writer', async () => {
    const ring = JSON.stringify({ a: keyA, b: keyB, c: randomBytes(32).toString('base64') })
    const ambiguous = new ProxyRegistryStore(db, new ProxyCredentialCipher(ring))
    await expect(ambiguous.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([{ key_id: 'a' }])
  })

  it('does not select a historical key when a stale replica repeats activation', async () => {
    await store.activateKey('b', 'a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([{ key_id: 'b' }])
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
    expect(await db.query('SELECT key_id FROM outbound_proxy_registration ORDER BY key_id')).toEqual([
      { key_id: 'a' },
      { key_id: 'b' },
    ])
    expect(await replay.rotation()).toEqual({ writer: 'b', candidate: null })
  })

  it('does not bootstrap a new key ring from a rotation command', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    const initial = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await expect(initial.activateKey('a', 'missing')).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT id AS key_id FROM outbound_proxy_key WHERE active')).toEqual([])
  })

  it('rejects a stale credential without blocking the next edit of the recycled name', async () => {
    const input = proxyCreate({ name: registration.name, url: registration.url })
    const { registration_id, url } = await store.create(org, input)
    const keys = () => db.query('SELECT xmin::text AS version, * FROM outbound_proxy_key')
    const before = await keys()
    const seal = jest.spyOn(cipher, 'seal')
    const lock = store['lockRegistration'].bind(store)
    const hook = jest
      .spyOn(store as unknown as { lockRegistration: typeof lock }, 'lockRegistration')
      .mockImplementationOnce(async (...args) => {
        await store.remove(org, registration.name, registration_id)
        await store.create(org, { ...input, url: 'https://other.example.com' })
        return lock(...args)
      })
    try {
      await expect(store.update(org, registration.name, { credential, registration_id, url })).rejects.toMatchObject({
        status: 409,
      })
      const current = await store.get(org, registration.name)
      expect(current.registration_id).not.toBe(registration_id)
      expect(current.url).toBe('https://other.example.com')
      expect(seal).not.toHaveBeenCalled()
      expect(await keys()).toEqual(before)
      expect(await db.query('SELECT id, envelope FROM outbound_proxy_registration')).toEqual([
        { id: current.registration_id, envelope: null },
      ])
      await expect(store.update(org, registration.name, { ...current, credential })).resolves.toMatchObject({
        credential_configured: true,
      })
      expect(seal).toHaveBeenCalledTimes(1)
    } finally {
      hook.mockRestore()
      seal.mockRestore()
    }
  })

  it('retains reads and rejects credential saves from a replica missing the new writer', async () => {
    const prior = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    const existing = await prior.create(org, proxyCreate(registration))
    await store.activateKey('b', 'a')
    await expect(prior.update(org, existing.name, { ...existing, credential })).rejects.toMatchObject({ status: 503 })
    expect(await prior.get(org, existing.name)).toEqual(existing)
    const [saved] = await db.query('SELECT id, url, envelope FROM outbound_proxy_registration')
    expect(saved.envelope.keyId).toBe('a')
    expect(cipher.open(saved.envelope, { organizationId: org, id: saved.id, url: saved.url })).toEqual(credential)
    const seal = jest.spyOn(cipher, 'seal')
    try {
      await store.reseal(org, existing.name)
      await store.reseal(org, existing.name)
      expect(seal).toHaveBeenCalledTimes(1)
    } finally {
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

  it('saves credentials in one transaction without updating the key row even on an insert conflict', async () => {
    const seal = jest.spyOn(cipher, 'seal')
    const sql = jest.spyOn(db.logger, 'logQuery')
    try {
      const { registration_id, url } = await create()
      await expect(create()).rejects.toMatchObject({ status: 409 })
      await store.update(org, registration.name, { registration_id, url, credential })
      const statements = sql.mock.calls.map(([query]) => query)
      expect(statements.filter((query) => query === 'START TRANSACTION')).toHaveLength(3)
      expect(statements.filter((query) => query === 'COMMIT')).toHaveLength(2)
      expect(statements.filter((query) => query === 'ROLLBACK')).toHaveLength(1)
      expect(
        statements.filter((query) => /\b(INSERT INTO|UPDATE|DELETE FROM) outbound_proxy_key\b/i.test(query)),
      ).toEqual([])
      expect(seal).toHaveBeenCalledTimes(3)
    } finally {
      seal.mockRestore()
      sql.mockRestore()
    }
  })
})
