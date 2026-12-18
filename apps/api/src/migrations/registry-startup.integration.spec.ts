import { readFileSync } from 'node:fs'
import { ProxyRouteStore } from '../box/outbound-proxy/proxy-route.store'
import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { createAdvisoryLockedDataSource } from '../database/advisory-locked-migrations'
import { DataSource } from 'typeorm'
import { baseDataSourceOptions } from './data-source'
import { IndexBoxOrganizationForProxy1795000000000 } from './pre-deploy/1795000000000-index-box-organization-for-proxy-migration'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const registryMigrations = join(__dirname, 'pre-deploy/179500000[01]*-migration.{ts,js}')
const runtimeReferences = join(__dirname, 'pre-deploy/1795153000000-*-migration.{ts,js}')
const proxyIntents = join(__dirname, 'pre-deploy/1797379200000-*-migration.{ts,js}')

databaseSuite('Registry migration at API startup (PostgreSQL)', () => {
  let schema: string
  let fixture: DataSource
  let sources: DataSource[]

  async function source(
    migrations: Array<string | typeof IndexBoxOrganizationForProxy1795000000000>,
    migrationsRun: boolean,
  ) {
    if (baseDataSourceOptions.type !== 'postgres') throw new Error('Requires PostgreSQL migration options')
    const database = await createAdvisoryLockedDataSource({
      ...baseDataSourceOptions,
      schema,
      entities: [],
      extra: { options: `-c search_path=${schema},public`, max: 1 },
      migrations,
      migrationsRun,
    })
    sources.push(database)
    return database
  }

  beforeEach(async () => {
    if (!['127.0.0.1', 'localhost', '::1'].includes(process.env.DB_HOST ?? '')) {
      throw new Error('Requires loopback PostgreSQL')
    }
    schema = `registry_startup_${randomUUID().replaceAll('-', '')}`
    sources = []
    fixture = await source([], false)
    await fixture.query(`CREATE SCHEMA "${schema}"`)
    await fixture.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await fixture.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL)')
  })

  afterEach(async () => {
    if (fixture?.isInitialized) {
      await fixture.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    }
    await Promise.all(sources.filter((database) => database.isInitialized).map((database) => database.destroy()))
  })

  const convert = readFileSync(join(__dirname, '../../scripts/convert-outbound-preview.sql'), 'utf8')
  async function preview() {
    await source([registryMigrations, runtimeReferences, proxyIntents], true)
    await fixture.query(`
      ALTER TABLE box ADD "outboundControl" jsonb, ADD "outboundControlDueAt" timestamptz,
        ADD "runnerId" uuid, ADD "prevRunnerId" uuid, ADD state text DEFAULT 'started',
        ADD "desiredState" text DEFAULT 'started', ADD pending boolean DEFAULT false;
      CREATE TABLE runner (id uuid PRIMARY KEY,"apiVersion" text);
      CREATE TABLE box_migration ("boxId" text PRIMARY KEY,state text);`)
    const org = randomUUID(),
      reg = randomUUID(),
      runner = randomUUID(),
      attempt = randomUUID()
    const boot = {
      runner_id: runner,
      attempt_id: attempt,
      registration_id: reg,
      registration_revision: '1',
      policy: { revision: randomUUID(), policy: { mode: 'enabled', allow_net: ['allowed.example'] } },
    }
    const launch = { key: boot, generation: randomUUID(), nativeId: 'native-box' }
    const binding = { epoch: randomUUID(), registration_id: reg, registration_revision: '1' }
    const control = {
      version: 1,
      revision: boot.policy.revision,
      bootstrapGeneration: attempt,
      managed: { runnerId: runner, epoch: binding.epoch, launch, binding, rolloutRetry: reg + ':2' },
    }
    await fixture.transaction(async (tx) => {
      await tx.query('INSERT INTO organization VALUES ($1)', [org])
      await tx.query("INSERT INTO runner VALUES ($1,'2')", [runner])
      await tx.query(
        `INSERT INTO outbound_proxy_registration(organization_id,id,name,current_revision,rollout_pending)
        VALUES ($1,$2,'egress',2,true)`,
        [org, reg],
      )
      await tx.query(
        `INSERT INTO outbound_proxy_revision(organization_id,registration_id,revision,url)
        VALUES ($1,$2,1,'https://old.example'), ($1,$2,2,'https://new.example')`,
        [org, reg],
      )
      await tx.query(
        `INSERT INTO box(id,"organizationId","runnerId","outboundControl","outboundControlDueAt")
        VALUES ('moving',$1,$2,$3,now()+interval '1 hour')`,
        [org, runner, control],
      )
      await tx.query(
        `INSERT INTO outbound_proxy_reference
        (organization_id,box_id,kind,registration_id,revision,runner_id,runtime_epoch,attempt_id,purpose)
        VALUES ($1,'moving','committed',$2,1,$3,$4,$5,'bootstrap')`,
        [org, reg, runner, binding.epoch, attempt],
      )
    })
    return { org, reg, runner, attempt, launch, binding }
  }

  it('keeps a stopped owner distinct from a later binding and aborts all rows on contradiction', async () => {
    const { launch, org } = await preview()
    const update = randomUUID()
    await fixture.query(`UPDATE outbound_proxy_reference SET purpose='update',attempt_id=$1`, [update])
    await fixture.query(`UPDATE box SET state='stopped',"desiredState"='stopped',"outboundControlDueAt"=NULL,
      "outboundControl"=jsonb_set("outboundControl",'{managed,retirement}','{"terminated":true,"resolved":true}')`)
    await fixture.query(`INSERT INTO box (id,"organizationId","outboundControl") VALUES ('zzz',$1,'{"pending":{}}')`, [
      org,
    ])
    await expect(fixture.query(convert)).rejects.toThrow('Unsettled preview operation')
    expect(await fixture.query('SELECT intent FROM outbound_proxy_reference')).toEqual([{ intent: null }])
    await fixture.query("DELETE FROM box WHERE id='zzz'")
    await fixture.query(convert)
    expect(await fixture.query('SELECT attempt_id,intent FROM outbound_proxy_reference')).toMatchObject([
      { attempt_id: update, intent: { ...launch, phase: 'stopped' } },
    ])
  })

  it('refuses an old writer and recovers a preview conversion on either side of commit', async () => {
    const { launch, binding, runner, attempt, org, reg } = await preview()
    const old = await source([], false)
    const read = async () => (await fixture.query('SELECT * FROM outbound_proxy_reference'))[0]
    const before = await read()
    expect(before.intent).toBeNull()
    await old.transaction(async (tx) => {
      await tx.query('UPDATE box SET "outboundControl"="outboundControl"')
      await expect(fixture.query(convert)).rejects.toMatchObject({ code: '55P03' })
    })
    await expect(
      fixture.transaction(async (tx) => {
        await tx.query(convert)
        throw new Error('interrupt before commit')
      }),
    ).rejects.toThrow('interrupt before commit')
    expect(await read()).toEqual(before)
    await fixture.query(convert)
    const [row] = await old.query('SELECT * FROM outbound_proxy_reference')
    expect(row).toEqual({
      ...before,
      organization_id: org,
      registration_id: reg,
      runner_id: runner,
      attempt_id: attempt,
      revision: 1,
      runtime_epoch: binding.epoch,
      intent: {
        ...launch,
        epoch: binding.epoch,
        phase: 'running',
        rotation: { revision: 2, after: expect.any(Number) },
      },
    })
    const routes = new ProxyRouteStore(fixture)
    expect(await routes.claimRotations()).toEqual([])
    await old.query(convert)
    expect(await read()).toEqual(row)
    await fixture.query(`UPDATE outbound_proxy_reference SET intent=jsonb_set(intent,'{nativeId}','"replacement"')`)
    await expect(fixture.query(convert)).rejects.toThrow('Conflicting proxy reference')
    expect((await read()).intent.nativeId).toBe('replacement')
  })

  it.each([
    'UPDATE runner SET "apiVersion"=\'0\'',
    'DELETE FROM outbound_proxy_reference',
    "UPDATE outbound_proxy_reference SET runtime_epoch='other'",
    "UPDATE outbound_proxy_reference SET attempt_id='other'",
    `UPDATE box SET "outboundControl"=jsonb_set("outboundControl",'{managed,launch,key,policy,extra}','true')`,
    "UPDATE outbound_proxy_reference SET kind='retained'",
    `UPDATE box SET "outboundControl"=jsonb_set("outboundControl",'{managed,pending}','{}')`,
    `UPDATE box SET "outboundControl"="outboundControl" #- '{managed,launch,nativeId}'`,
    "UPDATE box SET state='stopped', \"desiredState\"='stopped'",
    "INSERT INTO box_migration VALUES ('moving','pending_import')",
  ])('rejects incompatible preview data after %s', async (sql) => {
    await preview()
    await fixture.query(sql)
    await expect(fixture.query(convert)).rejects.toThrow(/preview/)
    expect(await fixture.query('SELECT 1 FROM outbound_proxy_reference WHERE intent IS NOT NULL')).toEqual([])
  })

  function validatedReference() {
    return fixture.query(`
      SELECT convalidated AS validated
      FROM pg_constraint
      WHERE contype = 'f'
        AND conrelid = 'outbound_proxy_reference'::regclass
        AND confrelid = 'box'::regclass
    `)
  }

  it.each(['missing', 'invalid'])('restores a %s index whose migration is recorded', async (indexState) => {
    const initial = await source([IndexBoxOrganizationForProxy1795000000000], true)
    expect(await initial.showMigrations()).toBe(false)
    await fixture.query('DROP INDEX CONCURRENTLY box_organization_id_proxy_idx')
    if (indexState === 'invalid') {
      const blocker = fixture.createQueryRunner()
      const builder = (await source([], false)).createQueryRunner()
      try {
        await blocker.startTransaction()
        await blocker.query('LOCK TABLE box IN ROW EXCLUSIVE MODE')
        await builder.query("SET statement_timeout = '500ms'")
        await expect(new IndexBoxOrganizationForProxy1795000000000().up(builder)).rejects.toMatchObject({
          code: '57014',
        })
      } finally {
        if (blocker.isTransactionActive) await blocker.rollbackTransaction()
        await Promise.all([blocker.release(), builder.release()])
      }
      expect(
        await fixture.query(`
        SELECT indisvalid AS valid FROM pg_index WHERE indexrelid = 'box_organization_id_proxy_idx'::regclass
      `),
      ).toEqual([{ valid: false }])
    }

    await source([registryMigrations], true)

    expect(await validatedReference()).toEqual([{ validated: true }])
    expect(
      await fixture.query(
        `
      SELECT count(*)::int AS records FROM migrations WHERE name = $1
    `,
        [IndexBoxOrganizationForProxy1795000000000.name],
      ),
    ).toEqual([{ records: 1 }])
  })

  it('serializes two startup migrations before they read the same pending history', async () => {
    await Promise.all([source([registryMigrations], true), source([registryMigrations], true)])
    expect(await fixture.query('SELECT name FROM migrations')).toHaveLength(3)
    expect(await validatedReference()).toEqual([{ validated: true }])
    expect(await fixture.query('SELECT name FROM migrations GROUP BY name HAVING count(*) <> 1')).toEqual([])
  }, 15000)

  it.each([false, true])('adds proxy-only recovery to a fresh or preview schema (preview=%s)', async (preview) => {
    if (preview) {
      await source([registryMigrations, runtimeReferences], true)
      await fixture.query('ALTER TABLE box ADD "outboundControl" jsonb, ADD "outboundControlDueAt" timestamptz')
    }
    const before = await fixture.query(
      "SELECT attname FROM pg_attribute WHERE attrelid = 'box'::regclass ORDER BY attnum",
    )
    const migrations = [registryMigrations, runtimeReferences, proxyIntents]
    const registry = await source(migrations, true)
    await source(migrations, true)
    expect(
      await fixture.query("SELECT attname FROM pg_attribute WHERE attrelid = 'box'::regclass ORDER BY attnum"),
    ).toEqual(before)
    expect(await fixture.query('SELECT name FROM migrations')).toHaveLength(5)
    const org = randomUUID()
    const reg = randomUUID()
    await fixture.query('INSERT INTO organization VALUES ($1)', [org])
    await fixture.query('INSERT INTO box VALUES ($1, $2)', ['box', org])
    await fixture.transaction(async (tx) => {
      await tx.query(
        `INSERT INTO outbound_proxy_registration (organization_id, id, name, current_revision)
        VALUES ($1, $2, 'proxy', 1)`,
        [org, reg],
      )
      await tx.query(
        `INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
        VALUES ($1, $2, 1, 'https://example.test')`,
        [org, reg],
      )
    })
    const insert = `INSERT INTO outbound_proxy_reference
      (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id, purpose, intent, retry_at)
      VALUES ($1, 'box', 'pending', $2, 1, 'runner', NULL, 'attempt', $3, '{"phase":"reserved"}', now())`
    await expect(fixture.query(insert, [org, reg, 'update'])).rejects.toMatchObject({ code: '23514' })
    await fixture.query(insert, [org, reg, 'bootstrap'])
    await expect(
      fixture.query("UPDATE outbound_proxy_reference SET kind = 'committed', runtime_epoch = 'epoch'"),
    ).rejects.toMatchObject({ code: '23514' })
    await expect(registry.undoLastMigration({ transaction: 'each' })).rejects.toThrow('outstanding proxy work')
    expect(await fixture.query('SELECT udp, intent, runtime_epoch FROM outbound_proxy_reference')).toEqual([
      { udp: 'blocked', intent: { phase: 'reserved' }, runtime_epoch: null },
    ])
    await fixture.query('DELETE FROM outbound_proxy_reference')
    await registry.undoLastMigration({ transaction: 'each' })
    expect(await registry.showMigrations()).toBe(true)
  })

  it('preserves populated Registry tables and history when schema rollback is requested', async () => {
    const registry = await source([registryMigrations], true)
    const org = randomUUID()
    const registration = randomUUID()
    await fixture.query('INSERT INTO organization VALUES ($1)', [org])
    await fixture.query('INSERT INTO box (id, "organizationId") VALUES ($1, $2)', ['test-box', org])
    await fixture.transaction(async (tx) => {
      await tx.query(
        `
        INSERT INTO outbound_proxy_registration (organization_id, id, name, current_revision)
        VALUES ($1, $2, 'proxy-test', 1)
      `,
        [org, registration],
      )
      await tx.query(
        `
        INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
        VALUES ($1, $2, 1, 'https://example.test')
      `,
        [org, registration],
      )
    })
    await fixture.query(
      `
      INSERT INTO outbound_proxy_reference
        (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id)
      VALUES ($1, 'test-box', 'committed', $2, 1, 'runner', 'epoch', 'committed-attempt'),
             ($1, 'test-box', 'pending', $2, 1, 'runner', 'epoch', 'pending-attempt')
    `,
      [org, registration],
    )

    const history = await fixture.query('SELECT name FROM migrations ORDER BY id')
    await expect(registry.undoLastMigration({ transaction: 'each' })).rejects.toThrow(
      'populated outbound proxy Registry',
    )
    expect(await fixture.query('SELECT kind FROM outbound_proxy_reference ORDER BY kind')).toEqual([
      { kind: 'committed' },
      { kind: 'pending' },
    ])
    expect(await fixture.query('SELECT name FROM migrations ORDER BY id')).toEqual(history)
  })
})
