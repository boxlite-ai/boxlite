import assert from 'node:assert/strict'
import { restoreBinding } from './proxy-disk'
import type { Runner } from '../entities/runner.entity'
import type { Box } from '../entities/box.entity'
import type { Checkpoint } from '../entities/checkpoint.entity'
import { createProxySchema } from '../tests/proxy-schema'
import { randomBytes, randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { ProxyRegistryStore } from './proxy-registry.store'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { proxyCreate } from './proxy-registration.input'
import { ProxyWorkStore } from './proxy-work.store'
import { JobStateHandlerService } from '../services/job-state-handler.service'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxDestroyAction } from '../managers/box-actions/box-destroy.action'
import { RunnerState } from '../enums/runner-state.enum'

const target = { organizationId: randomUUID(), runnerId: randomUUID(), boxId: 'testbox00001' }
const token = randomUUID()
const schema = 'work_' + randomUUID().replaceAll('-', '')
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
  const boot = () => db.transaction((tx) => work.reserveBoot(tx, target, 'office'))
  const bind = () => work.reserveUpdate(target, { proxy: 'office', udp: 'proxy' }, direct)
  const rows = () => db.query('SELECT * FROM outbound_proxy_reference')
  beforeAll(async () => {
    if (process.env.DB_HOST !== '127.0.0.1') throw Error('Only run against loopback PostgreSQL')
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT ?? 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: '-c search_path=' + schema },
    }).initialize()
    await db.query('CREATE SCHEMA "' + schema + '"')
    await db.query(`
      CREATE TABLE runner (id uuid primary key,"apiKey" text,"apiVersion" text,capabilities jsonb,state text,
        unschedulable boolean,draining boolean,"lastChecked" timestamptz);
      CREATE TABLE checkpoint("organizationId" uuid,environment jsonb,"sourceBoxId" text,state text,kind text);
      CREATE TABLE box_last_activity("boxId" varchar PRIMARY KEY,"lastActivityAt" timestamptz);
      CREATE TABLE box(id varchar PRIMARY KEY,"organizationId" uuid NOT NULL,"runnerId" uuid,
      state text,"desiredState" text,pending boolean,"creationAdmission" text,"outboundEnabled" boolean,
      "outboundAllowNet" text[], "outboundDenyNet" text[],"updatedAt" timestamptz DEFAULT now())`)
    await createProxySchema(db)
    await db.query('INSERT INTO organization VALUES($1)', [target.organizationId])
    registry = new ProxyRegistryStore(db, cipher)
    await registry.onModuleInit()
    await registry.create(target.organizationId, registration)
  })
  afterAll(async () => {
    if (!db?.isInitialized) return
    await db.query('DROP SCHEMA IF EXISTS "' + schema + '" CASCADE')
    await db.destroy()
  })
  beforeEach(async () => {
    publish.mockClear()
    work = replica()
    await db.query('TRUNCATE box,box_last_activity,runner,checkpoint CASCADE')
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
      "UPDATE outbound_proxy_reference SET intent=jsonb_set(intent,'{policy}',$1::jsonb) WHERE kind='pending'",
      [JSON.stringify(grant.policy)],
    )
    expect(await replica().authorize(ticket, token)).toEqual(grant)
  })

  it('does not interpret a historical retained pin as a direct Box', async () => {
    await bind()
    await db.query("UPDATE outbound_proxy_reference SET kind='retained', intent=NULL, retry_at=NULL")
    await expect(bind()).rejects.toMatchObject({ status: 409 })
    expect(await rows()).toHaveLength(1)
  })

  it('refuses credentials when the stored UDP preference disagrees with the reserved attempt', async () => {
    const ticket = await bind()
    await db.query("UPDATE outbound_proxy_reference SET udp='blocked' WHERE kind='pending'")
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
      { ...direct, recovery_gate: gate },
      { ...direct, attempt: '' },
    ]) {
      await expect(work.reserveUpdate(target, { proxy: 'office' }, proof)).rejects.toMatchObject({ status: 409 })
    }
    await db.query("INSERT INTO checkpoint (\"sourceBoxId\",state,kind) VALUES($1,'creating','full')", [target.boxId])
    await expect(bind()).rejects.toMatchObject({ status: 409 })
    await db.query("UPDATE checkpoint SET state='ready'")
    await db.query(`UPDATE runner SET "apiVersion"='0'`)
    await expect(bind()).rejects.toMatchObject({ status: 403 })
    expect(await rows()).toEqual([])
  })

  it('waits without locking the Box and checks the committed attempt under lock', async () => {
    const ticket = await work.reserveUpdate(target, { proxy: 'office' }, direct)
    const grant = await work.authorize(ticket, token)
    assert(grant.route)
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
    const update = () => work.reserveUpdate(target, { proxy: 'office' }, { ...direct, policy: rules })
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
    assert(grant.route)
    expect(grant.policy).toEqual({ ...rules, udp: 'blocked' })
    const proof = { ...direct, binding: grant.route.binding, attempt: ticket.attempt, policy: grant.policy }
    await expect(
      work.confirm(ticket, token, { ...proof, policy: { ...grant.policy, deny_net: [] } }),
    ).rejects.toMatchObject({ status: 409 })
    await expect(work.confirm(ticket, token, proof)).resolves.toBe('confirmed')
    expect((await db.query('SELECT "outboundDenyNet" FROM box'))[0].outboundDenyNet).toEqual(rules.deny_net)
    await expect(
      work.reserveUpdate(target, { rules: { mode: 'enabled', allow_net: [] } }, proof),
    ).rejects.toMatchObject({ status: 409 })
    const clear = await work.reserveUpdate(target, { rules: { mode: 'enabled', allow_net: [], deny_net: [] } }, proof)
    const cleared = await work.authorize(clear, token)
    expect(cleared.policy).toEqual({ mode: 'enabled', allow_net: [], udp: 'blocked' })
    await work.confirm(clear, token, { ...proof, attempt: clear.attempt, policy: cleared.policy })
    expect((await db.query('SELECT "outboundDenyNet" FROM box'))[0].outboundDenyNet).toBeNull()
  })

  it('reissues only the assigned grant after lost notification and releases only the saved relay', async () => {
    const results = await Promise.allSettled([bind(), bind()])
    expect(results.filter((r) => r.status === 'fulfilled')).toHaveLength(1)
    const ticket = await replica().poll(target.runnerId, token)
    assert(ticket)
    expect(ticket).toEqual({ ...target, attempt: expect.any(String) })
    await expect(work.authorize(ticket, randomUUID())).rejects.toMatchObject({ status: 403 })
    const grant = await work.authorize(ticket, token)
    assert(grant.route)
    expect(grant.route.credential).toEqual(registration.credential)
    assert(registration.credential)
    expect(JSON.stringify(await rows())).not.toContain(registration.credential.password)
    await db.query('UPDATE outbound_proxy_reference SET retry_at=now()')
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
    const clear = await work.reserveUpdate(target, { proxy: null }, live)
    const removal = await work.authorize(clear, token)
    expect(removal.route).toBeNull()
    const held = { ...direct, attempt: clear.attempt, recovery_gate: { ...direct.recovery_gate, unbind_pending: true } }
    await expect(work.confirm(clear, token, held)).resolves.toBe('settle_unbind')
    expect(await rows()).toHaveLength(2)
    expect(await next.authorize(clear, token)).toMatchObject({ operation: 'gate', action: 'settle_unbind' })
    await expect(next.confirm(clear, token, { ...held, recovery_gate: direct.recovery_gate })).resolves.toBe(
      'confirmed',
    )
    expect(await rows()).toEqual([])
  })
  it.each([true, false])('requires an exact opening receipt before notifying, late=%s', async (late) => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = await boot()
    const grant = await work.authorize(ticket, token)
    assert(grant.route)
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
    if (late) await db.query(`UPDATE outbound_proxy_reference SET intent=jsonb_set(intent,'{deadline}','1')`)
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

  it('keeps the pin until a stop receipt matches a destruction request', async () => {
    await db.query("UPDATE box SET state='unknown',pending=true")
    const ticket = await boot()
    const grant = await work.authorize(ticket, token)
    assert(grant.route)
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
    const install = async (ticket: Awaited<ReturnType<typeof bind>>) => {
      const grant = await work.authorize(ticket, token)
      assert(grant.route)
      const relay = { epoch: gate.epoch, generation: randomUUID() }
      const route = { ...direct, attempt: ticket.attempt, binding: grant.route.binding, policy: grant.policy }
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
    const pending = await work.reserveUpdate(target, { rules }, live)
    await expect(replica().reserveUpdate(target, change, live)).rejects.toMatchObject({ status: 409 })
    const updated = await install(pending)
    expect(updated.binding).toEqual(live.binding)
    await expect(replica().reserveUpdate(target, change, live)).rejects.toMatchObject({ status: 409 })
    const switched = await install(await replica().reserveUpdate(target, change, updated))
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
      target,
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
          revision: version.revision,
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

  it('keeps the stopped imported disk and original registration through a failed first boot', async () => {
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
        registration_revision: String(version.revision),
        epoch: operation,
      },
    }
    const before = { phase: 'stopped', disk, key }
    await db.query(
      `INSERT INTO outbound_proxy_reference
      (organization_id,box_id,kind,registration_id,revision,runner_id,runtime_epoch,attempt_id,purpose,udp,intent)
      VALUES($1,$2,'committed',$3,$4,$5,$6,$6,'bootstrap','blocked',$7)`,
      [
        target.organizationId,
        target.boxId,
        version.registration_id,
        version.revision,
        target.runnerId,
        operation,
        before,
      ],
    )
    await registry.update(target.organizationId, 'office', {
      registration_id: version.registration_id,
      revision: version.revision,
      credential: { username: 'rotated', password: randomUUID() },
    })
    await db.query("UPDATE box SET state='starting',pending=true")
    const ticket = await db.transaction((tx) => work.reserveBoot(tx, target, undefined))
    const grant = await replica().authorize(ticket, token)
    expect(grant).toMatchObject({
      operation: 'boot',
      disk,
      previous: null,
      route: { credential: registration.credential },
    })
    await db.query(`UPDATE outbound_proxy_reference SET intent=jsonb_set(intent,'{deadline}','1') WHERE kind='pending'`)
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
