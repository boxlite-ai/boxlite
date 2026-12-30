import assert from 'node:assert/strict'
import { restoreBinding } from './proxy-disk'
import type { Runner } from '../entities/runner.entity'
import type { Box } from '../entities/box.entity'
import type { Checkpoint } from '../entities/checkpoint.entity'
import { createProxySchema } from '../tests/proxy-schema'
import { IndexDatabase, testPostgres } from '../../../test/index-database'
import { randomBytes, randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { ProxyRegistryStore } from './proxy-registry.store'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { proxyCreate } from './proxy-registration.input'
import { ProxyWorkStore } from './proxy-work.store'
import { BoxService } from '../services/box.service'
import { BoxState } from '../enums/box-state.enum'
import { JobStateHandlerService } from '../services/job-state-handler.service'
import { JobService } from '../services/job.service'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxDestroyAction } from '../managers/box-actions/box-destroy.action'
import { RunnerState } from '../enums/runner-state.enum'

const target = { organizationId: randomUUID(), runnerId: randomUUID(), boxId: 'testbox00001' }
const caller = { userId: 'owner', keyHash: randomBytes(32).toString('hex') }
const requested = { ...target, caller }
const token = randomUUID()
const database = new IndexDatabase()
const cipher = new ProxyCredentialCipher(JSON.stringify({ a: randomBytes(32).toString('base64') }))
const gate = { epoch: randomUUID(), generation: randomUUID() }
const direct = {
  attempt: gate.generation,
  binding: null,
  policy: { mode: 'enabled', allow_net: ['example.org'] },
  recovery_gate: { ...gate, closed: false, sealed: false, unbind_pending: false },
  proxy_udp: null,
}
const registration = proxyCreate({
  name: 'office',
  url: 'https://proxy.example.org',
  credential: { username: 'guest', password: randomUUID() },
})
const withDb = process.env.DB_HOST ? describe : describe.skip
withDb('proxy reference owner on PostgreSQL', () => {
  let db: DataSource
  let work: ProxyWorkStore
  let registry: ProxyRegistryStore
  const publish = jest.fn().mockResolvedValue(undefined)
  const replica = () => new ProxyWorkStore(db, cipher, publish)
  const boot = () => db.transaction((tx) => work.reserveBoot(tx, requested, 'office'))
  const bind = () => work.reserveUpdate(requested, { proxy: 'office', udp: 'proxy' }, direct)
  const rows = () =>
    db.query(`SELECT id AS attempt_id,
    CASE WHEN "completedAt" IS NULL THEN 'pending' ELSE 'committed' END AS kind,
    payload::jsonb->>'udp' AS udp,COALESCE("resultMetadata"::jsonb,payload::jsonb->'intent') AS intent
    FROM job WHERE type='OUTBOUND_PROXY'`)
  beforeAll(async () => {
    await database.create(['127.0.0.1', 'localhost'])
    db = await new DataSource({
      ...testPostgres(),
      database: database.name,
    }).initialize()
    await db.query(`
      CREATE TABLE runner (id uuid primary key,"apiKey" text,"apiVersion" text,capabilities jsonb,state text,
        unschedulable boolean,draining boolean,"lastChecked" timestamptz);
      CREATE TABLE checkpoint("organizationId" uuid,environment jsonb,"sourceBoxId" text,state text,kind text);
      CREATE TABLE box_last_activity("boxId" varchar PRIMARY KEY,"lastActivityAt" timestamptz);
      CREATE TABLE box(id varchar PRIMARY KEY,"organizationId" uuid NOT NULL,"runnerId" uuid,
      state text,"desiredState" text,pending boolean,"creationAdmission" text,"outboundEnabled" boolean,
      "outboundAllowNet" text[], "outboundDenyNet" text[],"updatedAt" timestamptz DEFAULT now(),name text DEFAULT 'fresh')`)
    await createProxySchema(db)
    await db.query('INSERT INTO organization VALUES($1)', [target.organizationId])
    await db.query(`
      ALTER TABLE organization ADD app_hosting_permissions text[] DEFAULT '{}';
      CREATE TABLE "user"(id text PRIMARY KEY);
      INSERT INTO "user" VALUES ('owner');
      CREATE TABLE organization_user("organizationId" uuid, "userId" text, role text);
      CREATE TABLE organization_role_assignment("organizationId" uuid,"userId" text,"roleId" uuid);
      CREATE TABLE organization_role("organizationId" uuid, id uuid,"isGlobal" boolean, permissions text[]);
      CREATE TABLE api_key("organizationId" uuid,"userId" text,"keyHash" text,"expiresAt" timestamptz,permissions text[])`)
    await db.query("INSERT INTO organization_user VALUES ($1,'owner','owner')", [target.organizationId])
    registry = new ProxyRegistryStore(db, cipher)
    await registry.onModuleInit()
    await registry.create(target.organizationId, registration)
  })
  afterAll(async () => {
    try {
      if (db?.isInitialized) await db.destroy()
    } finally {
      await database.drop()
    }
  })
  beforeEach(async () => {
    publish.mockClear()
    await db.query('TRUNCATE api_key')
    await db.query("INSERT INTO api_key VALUES ($1,$2,$3,NULL,ARRAY['write:boxes'])", [
      target.organizationId,
      caller.userId,
      caller.keyHash,
    ])
    work = replica()
    await db.query('TRUNCATE job,box,box_last_activity,runner,checkpoint CASCADE')
    await db.query(
      `INSERT INTO runner VALUES($1,$2,'2','["outbound-proxy-v2"]','ready',false,false,clock_timestamp())`,
      [target.runnerId, token],
    )
    await db.query(`INSERT INTO box VALUES($1,$2,$3,'started','started',false,'admitted',true,ARRAY['example.org'])`, [
      target.boxId,
      target.organizationId,
      target.runnerId,
    ])
  })

  it('checks current Box access on another replica without putting caller identity on the poll ticket', async () => {
    const ticket = await bind()
    expect(Object.keys(ticket).sort()).toEqual(['attempt', 'boxId', 'organizationId', 'runnerId'])
    await db.query('DELETE FROM api_key')
    await expect(replica().authorize(ticket, token)).rejects.toMatchObject({ status: 403 })
    expect((await rows())[0].intent.phase).toBe('reserved')
  })

  it('releases an expired undelivered update only on exact evidence of the live predecessor', async () => {
    const ticket = await bind()
    await work.authorize(ticket, token)
    await db.query(`UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text`)
    await work.expireReservations()
    await replica().authorize(ticket, token)
    await expect(
      work.confirm(ticket, token, { ...direct, policy: { ...direct.policy, allow_net: [] } }),
    ).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toHaveLength(1)
    await expect(replica().confirm(ticket, token, direct)).resolves.toBe('confirmed')
    expect(await rows()).toEqual([])
    expect(await work.blocksOrdinaryLifecycle(target.boxId)).toBe(false)
    expect((await bind()).attempt).not.toBe(ticket.attempt)
  })

  it.each(['draining', 'unschedulable'])(
    'allows only reconciliation after a granted Runner becomes %s',
    async (state) => {
      const ticket = await bind()
      await work.authorize(ticket, token)
      await db.query('UPDATE runner SET draining=$1, unschedulable=$2', [
        state === 'draining',
        state === 'unschedulable',
      ])
      await expect(replica().authorize(ticket, token)).rejects.toMatchObject({ status: 403 })
      await db.query(`UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text`)
      await expect(work.authorize(ticket, randomUUID())).rejects.toMatchObject({ status: 403 })
      await expect(replica().authorize(ticket, token)).resolves.toMatchObject({ operation: 'abort_update' })
      await expect(work.confirm(ticket, token, direct)).resolves.toBe('confirmed')
      expect(await rows()).toEqual([])
      await expect(bind()).rejects.toMatchObject({ status: 403 })
    },
  )

  it('rejects a live confirmation that crosses its deadline while waiting on the Runner', async () => {
    const ticket = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.operation === 'apply' && grant.route && typeof grant.route === 'object')
    const proof = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    const writer = db.createQueryRunner()
    await writer.startTransaction()
    try {
      await writer.query('SELECT id FROM runner WHERE id=$1 FOR UPDATE', [target.runnerId])
      const deadline = Date.now() + 1500
      await db.query(
        `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}',to_jsonb($1::bigint))::text`,
        [deadline],
      )
      const outcome = work.confirm(ticket, token, proof).catch((error) => error)
      let blocked = false
      for (let i = 0; i < 60 && !blocked; i++) {
        const [locks] = await writer.query(`SELECT EXISTS(SELECT FROM pg_stat_activity
          WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid))) AS blocked`)
        blocked = locks.blocked
        if (!blocked) await new Promise((resolve) => setTimeout(resolve, 10))
      }
      await writer.query('SELECT pg_sleep_until(to_timestamp($1::double precision/1000))', [deadline])
      await writer.commitTransaction()
      expect(blocked).toBe(true)
      await expect(outcome).resolves.toMatchObject({ status: 409 })
    } finally {
      if (writer.isTransactionActive) await writer.rollbackTransaction()
      await writer.release()
    }
    expect(await db.query('SELECT "outboundProxyId" FROM box')).toEqual([{ outboundProxyId: null }])
    expect(publish).not.toHaveBeenCalled()
    await expect(replica().authorize(ticket, token)).resolves.toMatchObject({ operation: 'abort_update' })
  })

  it('settles a revoked grant only from the assigned Runner and the exact predecessor', async () => {
    const ticket = await bind()
    const grant = await work.authorize(ticket, token)
    assert(grant.operation === 'apply')
    await db.query('DELETE FROM api_key')
    await expect(replica().confirm(ticket, token, direct)).rejects.toMatchObject({ status: 403 })
    await expect(replica().authorize(ticket, randomUUID())).rejects.toMatchObject({ status: 403 })
    const abort = await replica().authorize(ticket, token)
    expect(abort).toEqual({
      operation: 'abort_update',
      owner: grant.owner,
      predecessor: null,
      previous: direct.attempt,
      expected: direct.policy,
    })
    expect(await rows()).toHaveLength(1)
    await expect(work.confirm(ticket, token, { ...direct, attempt: randomUUID() })).rejects.toMatchObject({
      status: 409,
    })
    await expect(work.confirm(ticket, token, direct)).resolves.toBe('confirmed')
    expect(await rows()).toEqual([])
    expect((await db.query('SELECT state FROM box'))[0].state).toBe('started')
  })

  it('pins the original proxy through revoked unbind cleanup and recovers a lost stop receipt', async () => {
    const first = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const start = await work.authorize(first, token)
    assert(start.operation === 'apply' && start.route && typeof start.route === 'object')
    const live = { ...direct, binding: start.route.binding, attempt: first.attempt, policy: start.policy }
    await work.confirm(first, token, live)
    const ticket = await work.reserveUpdate(requested, { proxy: null }, live)
    const grant = await work.authorize(ticket, token)
    await db.query('UPDATE api_key SET "expiresAt"=clock_timestamp()')
    const abort = await replica().authorize(ticket, token)
    expect(abort).toMatchObject({ operation: 'abort_update', owner: grant.owner, predecessor: start.owner })
    expect(await replica().authorize(ticket, token)).toEqual(abort)
    const proof = {
      box_id: ticket.boxId,
      owner: grant.owner,
      outcome: 'aborted',
      predecessor: start.owner,
      policy: live.policy,
    }
    await expect(work.confirm(ticket, token, { ...proof, predecessor: null })).rejects.toMatchObject({ status: 409 })
    await expect(work.confirm(ticket, randomUUID(), proof)).rejects.toMatchObject({ status: 403 })
    expect(await rows()).toHaveLength(2)
    await expect(replica().confirm(ticket, token, proof)).resolves.toBe('confirmed')
    expect(await rows()).toMatchObject([{ kind: 'committed', intent: { phase: 'stopped', key: start.owner } }])
    expect(await db.query('SELECT state,"desiredState","outboundProxyId" FROM box')).toEqual([
      { state: 'stopped', desiredState: 'stopped', outboundProxyId: start.route.binding.registration_id },
    ])
  })

  it('lets the second stopped Box progress while the first stop response is missing', async () => {
    const second = { ...requested, boxId: 'testbox00002' }
    await db.query(
      `INSERT INTO box (id,"organizationId","runnerId",state,"desiredState",pending,"creationAdmission","outboundEnabled","outboundAllowNet")
      VALUES ($1,$2,$3,'started','started',false,'admitted',true,ARRAY['example.org'])`,
      [second.boxId, target.organizationId, target.runnerId],
    )
    for (const box of [requested, second]) {
      const ticket = await work.reserveUpdate(box, { proxy: 'office' }, direct)
      const grant = await work.authorize(ticket, token)
      assert(grant.route && typeof grant.route === 'object')
      await work.confirm(ticket, token, {
        ...direct,
        attempt: ticket.attempt,
        binding: grant.route.binding,
        policy: grant.policy,
      })
    }
    await db.query(`UPDATE box SET "desiredState"='stopped',pending=true`)
    const first = await work.poll(target.runnerId, token)
    assert(first)
    const next = await replica().poll(target.runnerId, token)
    assert(next)
    expect(next.boxId).not.toBe(first.boxId)
    const grant = await work.authorize(next, token)
    await work.stopped(next, token, { box_id: next.boxId, owner: grant.owner, outcome: 'stopped' })
    await db.query(`UPDATE job SET "updatedAt"=now()-interval '3 seconds'`)
    expect(await replica().poll(target.runnerId, token)).toEqual(first)
  })

  it('refuses a fresh proxy boot after key expiry without reserving a route', async () => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    await db.query('UPDATE api_key SET "expiresAt"=clock_timestamp()')
    await expect(boot()).rejects.toMatchObject({ status: 403 })
    expect(await rows()).toEqual([])
  })

  it('stores unchanged rules once and reissues an exact grant on a different replica', async () => {
    const ticket = await bind()
    const [pending] = await rows()
    expect(pending.intent.expected).toEqual(direct.policy)
    expect(pending.intent.policy).toBeNull()
    const grant = await replica().authorize(ticket, token)
    expect(grant.expected).toEqual(direct.policy)
    expect(grant.policy).toEqual({ ...direct.policy, udp: 'proxy' })
    expect((await rows())[0].intent.policy).toBeNull()
    expect(await replica().authorize(ticket, token)).toEqual(grant)
  })

  it('accepts a full policy written before compaction', async () => {
    const ticket = await bind()
    const grant = await work.authorize(ticket, token)
    await db.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,policy}',$1::jsonb)::text WHERE "completedAt" IS NULL`,
      [JSON.stringify(grant.policy)],
    )
    expect(await replica().authorize(ticket, token)).toEqual(grant)
  })

  it('preserves the live login on a rules PUT and refreshes it on an explicit rebind', async () => {
    const first = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const grant = await work.authorize(first, token)
    assert(grant.route && typeof grant.route === 'object')
    const proof = { ...direct, attempt: first.attempt, binding: grant.route.binding, policy: grant.policy }
    await work.confirm(first, token, proof)
    const credential = { username: 'replacement', password: randomUUID() }
    const identity = { registration_id: grant.route.binding.registration_id, url: registration.url }
    await registry.update(target.organizationId, 'office', { ...identity, credential })
    try {
      const rules = { mode: 'enabled' as const, allow_net: ['updated.example.org'] }
      const update = await work.reserveUpdate(requested, { rules }, proof)
      const changed = await replica().authorize(update, token)
      expect(changed.route).toBe('keep')
      expect(JSON.stringify(changed)).not.toContain(credential.password)
      const saved = { ...proof, attempt: update.attempt, policy: changed.policy }
      await work.confirm(update, token, saved)
      const refresh = await work.reserveUpdate(requested, { proxy: 'office' }, saved)
      const replacement = await replica().authorize(refresh, token)
      expect(replacement.route).toMatchObject({ binding: proof.binding, credential })
      expect(replacement.policy).toMatchObject(rules)
    } finally {
      await registry.update(target.organizationId, 'office', { ...identity, credential: registration.credential })
    }
  })

  it('does not interpret a corrupted reservation as a direct Box', async () => {
    await bind()
    await db.query(`UPDATE job SET payload=(payload::jsonb-'intent')::text`)
    await expect(bind()).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toHaveLength(1)
  })

  it('refuses credentials when the stored UDP preference disagrees with the reserved attempt', async () => {
    const ticket = await bind()
    await db.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{udp}','"blocked"')::text WHERE "completedAt" IS NULL`,
    )
    await expect(work.authorize(ticket, token)).rejects.toMatchObject({ status: 409 })
  })

  it.each(['pending', 'rejected'])('refuses %s admission before reservation and after dispatch', async (admission) => {
    await db.query('UPDATE box SET "creationAdmission"=$1', [admission])
    await expect(bind()).rejects.toMatchObject({ status: 409 })
    await db.query("UPDATE box SET state='unknown'")
    await expect(boot()).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toEqual([])
    await db.query(`UPDATE box SET state='started',"creationAdmission"='admitted'`)
    const ticket = await bind()
    await db.query('UPDATE box SET "creationAdmission"=$1', [admission])
    await expect(work.authorize(ticket, token)).rejects.toMatchObject({ status: 409 })
  })
  it('rejects a partial first-binding proof, wrong rules, full capture and an old Runner before reservation', async () => {
    for (const proof of [
      { ...direct, binding: undefined },
      { ...direct, policy: { ...direct.policy, allow_net: [] } },
      { ...direct, recovery_gate: null },
      { ...direct, recovery_gate: gate },
      { ...direct, attempt: '' },
    ]) {
      await expect(work.reserveUpdate(requested, { proxy: 'office' }, proof)).rejects.toMatchObject({ status: 409 })
    }
    await db.query("INSERT INTO checkpoint (\"sourceBoxId\",state,kind) VALUES($1,'creating','full')", [target.boxId])
    await expect(bind()).rejects.toMatchObject({ status: 409 })
    await db.query("UPDATE checkpoint SET state='ready'")
    await db.query(`UPDATE runner SET "apiVersion"='0'`)
    await expect(bind()).rejects.toMatchObject({ status: 403 })
    expect(await rows()).toEqual([])
  })

  it('waits without locking the Box and checks the committed attempt under lock', async () => {
    const ticket = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const proof = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    const transactions = jest.spyOn(db, 'transaction')
    try {
      const waiting = work.waitForUpdate(ticket, { id: target.runnerId } as Runner, false)
      await new Promise((resolve) => setTimeout(resolve, 180))
      const duringWait = transactions.mock.calls.length
      await replica().confirm(ticket, token, proof)
      await expect(waiting).resolves.toMatchObject({ id: target.boxId })
      expect(duringWait).toBe(0)
      expect(transactions.mock.calls.length).toBeGreaterThan(duringWait)
    } finally {
      transactions.mockRestore()
    }
  })

  it('requires combined capabilities and exact denials on proxy switch and release', async () => {
    const rules = { mode: 'enabled', allow_net: ['example.org:443'], deny_net: ['[2606:4700:4700::1111]:443'] }
    const update = () => work.reserveUpdate(requested, { proxy: 'office' }, { ...direct, policy: rules })
    const capabilities = ['outbound-proxy-v2', 'extended-outbound']
    const set = () => db.query('UPDATE runner SET capabilities=$1', [JSON.stringify(capabilities)])
    await db.query('UPDATE box SET "outboundAllowNet"=$1,"outboundDenyNet"=$2', [rules.allow_net, rules.deny_net])
    await expect(update()).rejects.toMatchObject({ status: 403 })
    await set()
    await expect(update()).rejects.toMatchObject({ status: 403 })
    expect(await rows()).toEqual([])
    capabilities.push('extended_dual_stack')
    await set()
    const ticket = await update()
    capabilities.pop()
    await set()
    await expect(work.authorize(ticket, token)).rejects.toMatchObject({ status: 403 })
    capabilities.push('extended_dual_stack')
    await set()
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    expect(grant.policy).toEqual({ ...rules, udp: 'blocked' })
    const proof = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    await expect(
      work.confirm(ticket, token, { ...proof, policy: { ...grant.policy, deny_net: [] } }),
    ).rejects.toMatchObject({ status: 409 })
    await expect(work.confirm(ticket, token, proof)).resolves.toBe('confirmed')
    expect((await db.query('SELECT "outboundDenyNet" FROM box'))[0].outboundDenyNet).toEqual(rules.deny_net)
    await expect(
      work.reserveUpdate(requested, { rules: { mode: 'enabled', allow_net: [] } }, proof),
    ).rejects.toMatchObject({ status: 409 })
    const clear = await work.reserveUpdate(
      requested,
      { rules: { mode: 'enabled', allow_net: [], deny_net: [] } },
      proof,
    )
    const cleared = await work.authorize(clear, token)
    expect(cleared.policy).toEqual({ mode: 'enabled', allow_net: [], udp: 'blocked' })
    await work.confirm(clear, token, { ...proof, attempt: clear.attempt, policy: cleared.policy })
    expect((await db.query('SELECT "outboundDenyNet" FROM box'))[0].outboundDenyNet).toBeNull()
  })

  it('protects both registrations until the replacement UDP relay is open', async () => {
    const org = target.organizationId
    const first = await registry.get(org, registration.name)
    const second = await registry.create(org, { ...registration, name: 'branch' })
    const ticket = await work.reserveUpdate(requested, { proxy: first.name }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const before = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    await expect(work.confirm(ticket, token, before)).resolves.toBe('confirmed')
    const change = await work.reserveUpdate(requested, { proxy: second.name, udp: 'proxy' }, before)
    const next = await work.authorize(change, token)
    assert(next.route && typeof next.route === 'object')
    const relay = { epoch: gate.epoch, generation: randomUUID() }
    const proof = { ...direct, binding: next.route.binding, attempt: change.attempt, policy: next.policy }
    await expect(
      work.confirm(change, token, { ...proof, proxy_udp: { ...relay, phase: 'installed_closed' } }),
    ).resolves.toBe('release_udp')
    for (const row of [second, first]) {
      await expect(registry.remove(org, row.name, row.registration_id)).rejects.toMatchObject({ status: 409 })
    }
    await expect(replica().confirm(change, token, { ...proof, proxy_udp: { ...relay, phase: 'open' } })).resolves.toBe(
      'confirmed',
    )
    await registry.remove(org, first.name, first.registration_id)
    await expect(registry.remove(org, second.name, second.registration_id)).rejects.toMatchObject({ status: 409 })
    await registry.create(org, registration)
  })

  it('reissues only the assigned grant after lost notification and releases only the saved relay', async () => {
    const results = await Promise.allSettled([bind(), bind()])
    expect(results.filter((r) => r.status === 'fulfilled')).toHaveLength(1)
    const ticket = await replica().poll(target.runnerId, token)
    assert(ticket)
    expect(ticket).toEqual({ ...target, attempt: expect.any(String) })
    await expect(work.authorize(ticket, randomUUID())).rejects.toMatchObject({ status: 403 })
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    expect(grant.route.credential).toEqual(registration.credential)
    assert(registration.credential)
    expect(JSON.stringify(await rows())).not.toContain(registration.credential.password)
    await db.query(`UPDATE job SET "updatedAt"=now()-interval '3 seconds'`)
    const next = replica()
    expect(await next.poll(target.runnerId, token)).toEqual(ticket)
    expect(await next.authorize(ticket, token)).toEqual(grant)
    const relay = { epoch: gate.epoch, generation: randomUUID() }
    const proof = {
      ...direct,
      attempt: ticket.attempt,
      binding: grant.route.binding,
      policy: grant.policy,
      proxy_udp: { ...relay, phase: 'installed_closed' },
    }
    await expect(next.confirm(ticket, token, { ...proof, attempt: randomUUID() })).rejects.toMatchObject({
      status: 409,
    })
    await expect(next.confirm(ticket, token, { ...proof, policy: direct.policy })).rejects.toMatchObject({
      status: 409,
    })
    await expect(next.confirm(ticket, token, proof)).resolves.toBe('release_udp')
    expect(await replica().authorize(ticket, token)).toMatchObject({ operation: 'gate', action: 'release_udp', relay })
    const live = { ...proof, proxy_udp: { ...relay, phase: 'open' } }
    await expect(
      work.confirm(ticket, token, { ...live, proxy_udp: { ...live.proxy_udp, generation: randomUUID() } }),
    ).rejects.toMatchObject({ status: 409 })
    await expect(work.confirm(ticket, token, live)).resolves.toBe('confirmed')
    await expect(next.authorize(ticket, token)).rejects.toMatchObject({ status: 409 })
    const clear = await work.reserveUpdate(requested, { proxy: null }, live)
    const removal = await work.authorize(clear, token)
    expect(removal.route).toBeNull()
    const held = { ...direct, attempt: clear.attempt, recovery_gate: { ...direct.recovery_gate, unbind_pending: true } }
    await expect(work.confirm(clear, token, held)).resolves.toBe('settle_unbind')
    expect(await rows()).toHaveLength(2)
    expect(await db.query('SELECT "outboundProxyId","outboundProxyUdp" FROM box')).toEqual([
      { outboundProxyId: null, outboundProxyUdp: false },
    ])
    await expect(
      registry.remove(target.organizationId, 'office', grant.route.binding.registration_id),
    ).rejects.toMatchObject({ status: 409 })
    expect(await next.authorize(clear, token)).toMatchObject({
      operation: 'gate',
      action: 'settle_unbind',
      policy: removal.policy,
    })
    await expect(next.confirm(clear, token, { ...held, recovery_gate: direct.recovery_gate })).resolves.toBe(
      'confirmed',
    )
    expect(await rows()).toEqual([])
  })
  it.each(['release_udp', 'settle_unbind', 'lost_unbind'])('finishes an accepted stop during %s', async (phase) => {
    let ticket = await bind()
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const relay = { epoch: gate.epoch, generation: randomUUID() }
    const proof = {
      ...direct,
      attempt: ticket.attempt,
      binding: grant.route.binding,
      policy: grant.policy,
      proxy_udp: { ...relay, phase: 'installed_closed' },
    }
    expect(await work.confirm(ticket, token, proof)).toBe('release_udp')
    if (phase !== 'release_udp') {
      const live = { ...proof, proxy_udp: { ...relay, phase: 'open' } }
      await work.confirm(ticket, token, live)
      ticket = await work.reserveUpdate(requested, { proxy: null }, live)
      await work.authorize(ticket, token)
      expect(
        await work.confirm(ticket, token, {
          ...direct,
          attempt: ticket.attempt,
          recovery_gate: { ...direct.recovery_gate, unbind_pending: true },
        }),
      ).toBe('settle_unbind')
    }
    const prior = await work.authorize(ticket, token)
    expect(prior.operation).toBe('gate')
    await db.query(`UPDATE box SET "desiredState"='stopped',pending=true`)
    const cleanup = await replica().authorize(ticket, token)
    expect(await replica().authorize(ticket, token)).toEqual(cleanup)
    expect(cleanup.owner).toEqual(prior.owner)
    if (phase === 'release_udp') {
      expect(cleanup.operation).toBe('stop')
      const stopped = { box_id: target.boxId, owner: prior.owner, outcome: 'stopped' }
      await expect(work.stopped(ticket, token, { ...stopped, owner: null })).rejects.toMatchObject({ status: 409 })
      await replica().stopped(ticket, token, stopped)
      expect(await rows()).toMatchObject([{ kind: 'committed', intent: { phase: 'stopped', key: prior.owner } }])
    } else {
      expect(cleanup.operation).toBe('abort_update')
      if (phase === 'lost_unbind') {
        await replica().confirm(ticket, token, { ...direct, attempt: ticket.attempt })
        expect(await work.blocksOrdinaryLifecycle(target.boxId)).toBe(false)
        expect(await db.query('SELECT "desiredState",pending FROM box')).toEqual([
          { desiredState: 'stopped', pending: true },
        ])
        return
      }
      await replica().confirm(ticket, token, {
        box_id: ticket.boxId,
        owner: prior.owner,
        outcome: 'aborted',
        predecessor: null,
        policy: direct.policy,
      })
      expect(await rows()).toEqual([])
    }
    expect(await db.query('SELECT state,pending FROM box')).toEqual([{ state: 'stopped', pending: false }])
  })

  it.each(['fresh', 'granted', 'switch'])('expires %s without a poll, even on concurrent sweeps', async (kind) => {
    if (kind !== 'switch') await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = kind === 'switch' ? await bind() : await boot()
    if (kind === 'granted') await work.authorize(ticket, token)
    await db.query(`UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text`)
    const sweep = () =>
      new JobService(
        { find: jest.fn().mockResolvedValue([]) } as never,
        {} as never,
        {} as never,
        {} as never,
        replica(),
      ).handleStaleJobs()
    await Promise.all([sweep(), sweep()])
    if (kind === 'granted') {
      expect((await rows())[0].intent.phase).toBe('retire')
      expect(await replica().authorize(ticket, token)).toMatchObject({ operation: 'retire' })
      expect(publish).not.toHaveBeenCalled()
      return
    }
    expect(await rows()).toEqual([])
    await expect(replica().authorize(ticket, token)).rejects.toMatchObject({ status: 409 })
    const [state] = await db.query('SELECT state,"desiredState","creationAdmission" FROM box')
    expect(state.creationAdmission).toBe('admitted')
    expect(state.desiredState).toBe(kind === 'fresh' ? 'destroyed' : 'started')
    expect(publish).toHaveBeenCalledTimes(kind === 'fresh' ? 1 : 0)
  })

  it.each([true, false])('cancels an expired reservation before any grant (boot=%s)', async (startup) => {
    if (startup) await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = startup ? await boot() : await bind()
    await db.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text WHERE "completedAt" IS NULL`,
    )
    const prepare = jest.fn()
    await expect(replica().authorize(ticket, token, prepare)).rejects.toMatchObject({ status: 409 })
    expect(prepare).not.toHaveBeenCalled()
    expect(await rows()).toEqual([])
    expect((await db.query('SELECT state FROM box'))[0].state).toBe(startup ? 'error' : 'started')
    expect(publish).toHaveBeenCalledTimes(startup ? 1 : 0)
  })

  it('rolls back failed preparation and allows only inspection after the first boot grant', async () => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = await boot()
    const prepare = jest.fn().mockRejectedValueOnce(new Error('unavailable')).mockResolvedValue({ create: true })
    await expect(work.authorize(ticket, token, prepare)).rejects.toThrow('unavailable')
    expect((await rows())[0].intent.phase).toBe('reserved')
    await expect(replica().authorize(ticket, token, prepare)).resolves.toMatchObject({
      operation: 'boot',
      payload: { create: true },
    })
    await db.query(`UPDATE job SET "updatedAt"=now()-interval '3 seconds'`)
    const retry = await replica().poll(target.runnerId, token)
    expect(retry).toEqual(ticket)
    assert(retry)
    const result = await replica().authorize(retry, token, prepare)
    expect(prepare).toHaveBeenCalledTimes(2)
    expect(result).toEqual({ operation: 'inspect' })
  })

  it.each([true, false])('requires an exact opening receipt before notifying, late=%s', async (late) => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = await boot()
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const proof = {
      attempt: ticket.attempt,
      binding: grant.route.binding,
      policy: { ...direct.policy, udp: 'blocked' },
      proxy_udp: null,
      recovery_gate: { ...grant.gate, closed: true, sealed: false, unbind_pending: false },
    }
    await expect(work.confirm(ticket, token, proof)).resolves.toBe('release')
    expect(publish).not.toHaveBeenCalled()
    expect(await replica().authorize(ticket, token)).toMatchObject({ action: 'release' })
    if (late)
      await db.query(
        `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text WHERE "completedAt" IS NULL`,
      )
    const open = { ...proof, recovery_gate: { ...proof.recovery_gate, closed: false } }
    await expect(replica().confirm(ticket, token, open)).resolves.toBe(late ? 'retire' : 'confirmed')
    expect((await db.query('SELECT state FROM box'))[0].state).toBe(late ? 'unknown' : 'started')
    if (late) {
      const cleanup = await work.authorize(ticket, token)
      expect(cleanup).toMatchObject({ operation: 'retire', preserve: false })
      const done = {
        box_id: target.boxId,
        owner: cleanup.owner,
        outcome: 'retired',
        removed: true,
        volumes_removed: true,
      }
      await expect(work.retired(ticket, token, { ...done, volumes_removed: false })).rejects.toMatchObject({
        status: 409,
      })
      await expect(
        work.retired(ticket, token, { ...done, owner: { ...cleanup.owner, attempt: randomUUID() } }),
      ).rejects.toMatchObject({ status: 409 })
      expect(await rows()).toHaveLength(1)
      await replica().retired(ticket, token, done)
      expect((await db.query('SELECT state FROM box'))[0].state).toBe('error')
      expect(await rows()).toEqual([])
      await expect(work.authorize(ticket, token)).rejects.toMatchObject({ status: 409 })
    } else {
      await expect(work.confirm(ticket, token, proof)).rejects.toMatchObject({ status: 409 })
      await expect(work.confirm(ticket, token, open)).resolves.toBe('confirmed')
      await expect(work.confirm(ticket, randomUUID(), open)).rejects.toMatchObject({ status: 403 })
    }
    expect(publish).toHaveBeenCalledTimes(1)
    expect(publish.mock.calls[0][0].state).toBe(late ? 'error' : 'started')
  })
  it('does not let an ordinary start completion commit a proxy boot or release its lock', async () => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    await boot()
    const [box] = await db.query('SELECT * FROM box')
    const repository = { findOne: jest.fn().mockResolvedValue(box), update: jest.fn() }
    const locks = { unlock: jest.fn().mockResolvedValue(undefined) }
    const receiver = new JobStateHandlerService(
      repository as never,
      locks as never,
      {} as never,
      {} as never,
      {} as never,
      undefined,
      undefined,
      undefined,
      undefined,
      work,
    )
    await receiver.handleJobCompletion(
      new Job({
        id: randomUUID(),
        type: JobType.START_BOX,
        status: JobStatus.COMPLETED,
        resourceType: ResourceType.BOX,
        resourceId: box.id,
        runnerId: target.runnerId,
      }),
    )
    expect(repository.update).not.toHaveBeenCalled()
    expect(locks.unlock).not.toHaveBeenCalled()
  })

  it('authorizes a bound restart on a new replica while credential writes are paused', async () => {
    const ticket = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    await work.confirm(ticket, token, {
      ...direct,
      binding: grant.route.binding,
      attempt: ticket.attempt,
      policy: grant.policy,
    })
    await db.query(`UPDATE box SET "desiredState"='stopped'`)
    const stop = await work.authorize(ticket, token)
    await work.stopped(ticket, token, { box_id: ticket.boxId, owner: stop.owner, outcome: 'stopped' })
    await db.query('UPDATE outbound_proxy_key SET active=false WHERE active')
    try {
      await new ProxyRegistryStore(db, cipher).onModuleInit()
      const next = replica()
      await db.query(`UPDATE box SET "desiredState"='started'`)
      const [stopped] = await db.query('SELECT * FROM box')
      await next.ownsLifecycle(stopped)
      const retry = await next.poll(target.runnerId, token)
      assert(retry)
      const restart = await next.authorize(retry, token)
      expect(restart).toMatchObject({
        operation: 'boot',
        previous: ticket.attempt,
        route: {
          binding: { registration_id: grant.route.binding.registration_id },
          credential: registration.credential,
        },
      })
      expect(await db.query('SELECT id FROM outbound_proxy_key WHERE active')).toEqual([])
    } finally {
      await db.query("UPDATE outbound_proxy_key SET active=true WHERE id='a'")
    }
  })

  it('verifies spontaneous shutdown on the assigned boot before permitting a restart', async () => {
    const ticket = await work.reserveUpdate(requested, { proxy: 'office' }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const proof = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    await work.confirm(ticket, token, proof)
    const service: BoxService = Object.assign(Object.create(BoxService.prototype), { proxyBoots: work })
    const [snapshot] = await db.query('SELECT * FROM box')
    await service.updateState(target.boxId, BoxState.STOPPED, false, undefined, undefined, snapshot)
    expect(await db.query('SELECT state FROM box')).toEqual([{ state: 'started' }])
    expect(await replica().poll(target.runnerId, token)).toEqual(ticket)
    const check = await replica().authorize(ticket, token)
    expect(check.operation).toBe('verify_exit')
    const receipt = { box_id: target.boxId, owner: check.owner, outcome: 'exited' }
    await expect(work.stopped(ticket, token, { ...receipt, owner: null })).rejects.toMatchObject({ status: 409 })
    await replica().stopped(ticket, token, receipt)
    expect(await db.query('SELECT state FROM box')).toEqual([{ state: 'stopped' }])
    await db.query('UPDATE box SET "desiredState"=\'started\'')
    const [stopped] = await db.query('SELECT * FROM box')
    await work.ownsLifecycle(stopped)
    expect(await work.poll(target.runnerId, token)).toMatchObject({
      attempt: expect.not.stringMatching(ticket.attempt),
    })
    await expect(work.stopped(ticket, token, receipt)).rejects.toMatchObject({ status: 409 })
  })

  it('keeps the pin until a stop receipt matches a destruction request', async () => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = await boot()
    const grant = await work.authorize(ticket, token)
    assert(grant.route && typeof grant.route === 'object')
    const proof = {
      attempt: ticket.attempt,
      binding: grant.route.binding,
      policy: { ...direct.policy, udp: 'blocked' },
      proxy_udp: null,
      recovery_gate: { ...grant.gate, closed: true, sealed: false, unbind_pending: false },
    }
    await work.confirm(ticket, token, proof)
    await work.confirm(ticket, token, { ...proof, recovery_gate: { ...proof.recovery_gate, closed: false } })
    await db.query(`UPDATE box SET "desiredState"='destroyed',pending=true`)
    expect(await replica().poll(target.runnerId, token)).toEqual(ticket)
    const runner = {
      findOneOrFail: jest.fn().mockResolvedValue({ id: target.runnerId, state: RunnerState.READY, apiVersion: '2' }),
    }
    const adapter = { boxInfo: jest.fn().mockResolvedValue({ state: 'started' }), destroyBox: jest.fn() }
    const action = new BoxDestroyAction(
      runner as never,
      { create: async () => adapter } as never,
      {} as never,
      {} as never,
      work,
    )
    jest.spyOn(action as any, 'updateBoxState').mockResolvedValue(undefined)
    await action.run((await db.query('SELECT * FROM box'))[0], {} as never)
    expect(adapter.destroyBox).not.toHaveBeenCalled()
    const stop = await work.authorize(ticket, token)
    expect(stop.operation).toBe('stop')
    const stopped = { box_id: target.boxId, owner: stop.owner, outcome: 'stopped' }
    await expect(work.stopped(ticket, token, { ...stopped, owner: null })).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toHaveLength(1)
    await replica().stopped(ticket, token, stopped)
    expect(await db.query('SELECT state,"desiredState",pending FROM box')).toEqual([
      { state: 'stopped', desiredState: 'destroyed', pending: true },
    ])
    expect(await rows()).toHaveLength(1)
    expect(await work.poll(target.runnerId, token)).toBeUndefined()
    await action.run((await db.query('SELECT * FROM box'))[0], {} as never)
    expect(adapter.destroyBox).toHaveBeenCalledTimes(1)
  })
  it('preserves dual-stack rules and UDP when a switch races a rule replacement', async () => {
    await registry.create(target.organizationId, proxyCreate({ name: 'backup', url: 'https://backup.example.org' }))
    await db.query('UPDATE runner SET capabilities=$1', [
      JSON.stringify(['outbound-proxy-v2', 'extended-outbound', 'extended_dual_stack']),
    ])
    const install = async (ticket: Awaited<ReturnType<typeof bind>>, previous?: { binding: unknown }) => {
      const grant = await work.authorize(ticket, token)
      assert(grant.route)
      if (previous) expect(grant.route).toBe('keep')
      const relay = { epoch: gate.epoch, generation: randomUUID() }
      const binding = grant.route === 'keep' ? previous?.binding : grant.route.binding
      const route = { ...direct, attempt: ticket.attempt, binding, policy: grant.policy }
      const closed = { ...route, proxy_udp: { ...relay, phase: 'installed_closed' } }
      await expect(work.confirm(ticket, token, closed)).resolves.toBe('release_udp')
      const open = { ...route, proxy_udp: { ...relay, phase: 'open' } }
      await expect(replica().confirm(ticket, token, open)).resolves.toBe('confirmed')
      return open
    }
    const live = await install(await bind())
    const rules = {
      mode: 'enabled' as const,
      allow_net: ['example.org:443', '[2606:4700:4700::1111]:443'],
      deny_net: ['1.1.1.1:8443', '[2606:4700:4700::1111]:8443'],
    }
    const change = { proxy: 'backup' }
    const pending = await work.reserveUpdate(requested, { rules }, live)
    await expect(replica().reserveUpdate(requested, change, live)).rejects.toMatchObject({ status: 409 })
    const updated = await install(pending, live)
    expect(updated.binding).toEqual(live.binding)
    await expect(replica().reserveUpdate(requested, change, live)).rejects.toMatchObject({ status: 409 })
    const switched = await install(await replica().reserveUpdate(requested, change, updated))
    expect(switched.binding).not.toEqual(live.binding)
    expect(switched.policy).toEqual({ ...rules, udp: 'proxy' })
    expect(await rows()).toMatchObject([{ kind: 'committed', udp: 'proxy', attempt_id: switched.attempt }])
  })

  it('waits for a concurrent policy writer, refuses its stale probe and merges the newly saved rules', async () => {
    const writer = db.createQueryRunner()
    await writer.startTransaction()
    const rules = ['new.example.org:443']
    const denies = ['1.1.1.1:443']
    await db.query(`UPDATE runner SET capabilities='["outbound-proxy-v2","extended-outbound"]'`)
    let waited = false
    try {
      await writer.query('UPDATE box SET "outboundAllowNet"=$1,"outboundDenyNet"=$2 WHERE id=$3', [
        rules,
        denies,
        target.boxId,
      ])
      const stale = expect(bind()).rejects.toMatchObject({ status: 409 })
      for (let i = 0; i < 60 && !waited; i++) {
        const [locks] = await writer.query(`SELECT EXISTS(SELECT FROM pg_stat_activity
          WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid))) AS blocked`)
        waited = locks.blocked
        if (!waited) await new Promise((resolve) => setTimeout(resolve, 10))
      }
      await writer.commitTransaction()
      await stale
    } finally {
      if (writer.isTransactionActive) await writer.rollbackTransaction()
      await writer.release()
    }
    expect(waited).toBe(true)
    expect(await rows()).toEqual([])
    const ticket = await work.reserveUpdate(
      requested,
      { proxy: 'office' },
      { ...direct, policy: { ...direct.policy, allow_net: rules, deny_net: denies } },
    )
    expect((await replica().authorize(ticket, token)).policy).toEqual({
      mode: 'enabled',
      allow_net: rules,
      deny_net: denies,
      udp: 'blocked',
    })
  })

  it('compares the saved deny marker before restoring a pinned proxy', async () => {
    const version = await registry.get(target.organizationId, 'office')
    const box = {
      id: target.boxId,
      ...target,
      outboundEnabled: true,
      outboundAllowNet: ['example.org:443'],
      outboundDenyNet: null,
    } as unknown as Box
    const identity = { sourceBoxId: 'otherbox', exportJobId: randomUUID(), arcPath: 'saved' }
    const id = randomUUID()
    const checkpoint = {
      ...identity,
      id,
      organizationId: box.organizationId,
      kind: 'disk',
      archive: { ...identity, checkpointId: id },
      environment: {
        outboundEnabled: true,
        outboundAllowNet: box.outboundAllowNet,
        outboundDenyNet: [],
        outboundProxy: {
          organizationId: box.organizationId,
          registrationId: version.registration_id,
          udp: 'blocked',
        },
      },
    } as unknown as Checkpoint
    const restore = () =>
      db.transaction(async (tx) => {
        jest
          .spyOn(tx, 'findOne')
          .mockResolvedValue({ apiVersion: '2', capabilities: ['outbound-proxy-v2', 'extended-outbound'] })
        await restoreBinding(tx, box, checkpoint, randomUUID(), 1, 'imported')
      })
    await expect(restore()).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toEqual([])
    box.outboundDenyNet = []
    await restore()
    expect(await rows()).toHaveLength(1)
  })

  it('uses current credentials and preserves the imported disk when its first boot fails', async () => {
    const version = await registry.get(target.organizationId, 'office')
    const operation = randomUUID()
    const disk = { nativeId: 'imported', restoreKey: target.boxId + '/2/' + operation }
    const key = {
      organization: target.organizationId,
      runner: target.runnerId,
      attempt: operation,
      gate: { epoch: operation, generation: operation },
      udp: 'blocked',
      binding: {
        registration_id: version.registration_id,
        epoch: operation,
      },
    }
    const before = { phase: 'stopped', disk, key }
    await db.query('UPDATE box SET "outboundProxyId"=$1', [version.registration_id])
    await db.query(
      `INSERT INTO job(id,version,type,status,"runnerId","resourceType","resourceId",payload,"resultMetadata","completedAt")
      VALUES($1,1,'OUTBOUND_PROXY','COMPLETED',$2,'BOX',$3,$4,$5,now())`,
      [
        operation,
        target.runnerId,
        target.boxId,
        { pin: version.registration_id, purpose: 'bootstrap', udp: 'blocked' },
        before,
      ],
    )
    const replacement = { username: 'rotated', password: randomUUID() }
    await registry.update(target.organizationId, 'office', {
      registration_id: version.registration_id,
      url: registration.url,
      credential: replacement,
    })
    await db.query("UPDATE box SET state='starting',pending=true")
    const ticket = await db.transaction((tx) => work.reserveBoot(tx, target, undefined))
    const grant = await replica().authorize(ticket, token)
    expect(grant).toMatchObject({
      operation: 'boot',
      disk,
      previous: null,
      route: { credential: replacement },
    })
    await db.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent,deadline}','1')::text WHERE "completedAt" IS NULL`,
    )
    const retire = await replica().authorize(ticket, token)
    expect(retire).toMatchObject({ operation: 'retire', preserve: true })
    const proof = { box_id: target.boxId, owner: retire.owner, outcome: 'retired' }
    await expect(work.retired(ticket, token, { ...proof, removed: true, volumes_removed: true })).rejects.toMatchObject(
      { status: 409 },
    )
    await replica().retired(ticket, token, { ...proof, preserved: true })
    expect(await rows()).toEqual([expect.objectContaining({ intent: before })])
    expect((await db.query('SELECT state FROM box'))[0].state).toBe('stopped')
  })
})
