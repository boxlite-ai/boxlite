// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0
import { BoxMigrationManager } from './box-migration.manager'
import { BoxMigration } from '../entities/box-migration.entity'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxMigrationState as State } from '../enums/box-migration-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { migrationTargets, restoreRequest } from '../utils/runner-migration'

function sourceBox() {
  const box = Object.assign(new Box('us'), {
    id: 'x',
    runnerId: 'a',
    organizationId: 'org',
    state: BoxState.STOPPED,
    desiredState: BoxDesiredState.STOPPED,
    pending: false,
    updatedAt: new Date(),
  })
  const m = Object.assign(new BoxMigration(), {
    box,
    boxId: box.id,
    operationId: 'round',
    sourceRunnerId: 'a',
    state: State.PENDING_EXPORT,
    updatedAt: box.updatedAt,
  })
  const source = Object.assign(new Runner({ region: 'us', name: 'a', apiKey: 'key', apiVersion: '2' }), {
    id: 'a',
    draining: true,
    state: RunnerState.READY,
    capabilities: ['checkpoint-migration-v2'],
  })
  const builder = { innerJoin: () => builder, where: () => builder, getExists: async () => true }
  const em = {
    findOne: async (type: unknown) => (type === Box ? box : type === Runner ? source : m),
    createQueryBuilder: () => builder,
    query: jest.fn(async (sql: string) => (sql.includes('pg_try_advisory_xact_lock') ? [{ acquired: true }] : [])),
    save: jest.fn(),
    delete: jest.fn(),
    update: jest.fn(),
    findOneByOrFail: async () => ({ id: m.activeJobId }),
  }
  const db = {
    getRepository: () => ({ find: async () => [m] }),
    transaction: <T>(_isolation: string, run: (manager: typeof em) => Promise<T>) => run(em),
  }
  const jobs = { createJob: jest.fn(async () => ({ id: 'export', runnerId: 'a' })), notifyRunner: jest.fn() }
  const receiver = { handleJobCompletion: jest.fn() }
  const config = { get: jest.fn(() => 'gs://test-bucket/captures/') }
  const runners = { findAvailableRunners: jest.fn(async () => []) }
  const manager = new BoxMigrationManager(
    db as any,
    runners as any,
    jobs as any,
    receiver as any,
    config as any,
    {} as any,
  )
  return { manager, box, m, source, config, jobs, em, receiver }
}

it.each(['volumes', 'secrets', 'storage', 'runner'])(
  'reports %s blocking export and leaves ownership on A',
  async (condition) => {
    const { box, m, source, config, jobs, manager } = sourceBox()
    if (condition === 'volumes') box.volumes = [{ volumeId: 'disk' }] as any
    if (condition === 'secrets') box.secrets = [{ secretId: 'key' }] as any
    if (condition === 'runner') source.capabilities = []
    if (condition === 'storage') config.get.mockReturnValue(undefined)
    await manager.submitMigrationJobs()
    expect(m.blockReason).toBeTruthy()
    expect(jobs.createJob).not.toHaveBeenCalled()
    expect(box.runnerId).toBe('a')
  },
)

it('replays the existing job on a second tick and retains its export identity', async () => {
  const { manager, jobs, receiver, m } = sourceBox()
  await manager.submitMigrationJobs()
  await manager.submitMigrationJobs()
  expect(jobs.createJob).toHaveBeenCalledTimes(1)
  expect(m.arcPath).toBe('gs://test-bucket/captures/migrations/org/round/archive.boxlite')
  expect(m.exportJobId).toBe('export')
  expect(receiver.handleJobCompletion).toHaveBeenCalledWith({ id: 'export' }, 'skip_locked')
})

it('skips a migration that disappears between the sweep and the row lock', async () => {
  const { manager, em, jobs } = sourceBox()
  jest.spyOn(em, 'findOne').mockResolvedValueOnce(null)
  await manager.submitMigrationJobs()
  expect(jobs.createJob).not.toHaveBeenCalled()
  expect(em.save).not.toHaveBeenCalled()
})

it('reclaims the export when the archive receipt is missing', async () => {
  const { manager, m, jobs, em } = sourceBox()
  m.state = State.PENDING_IMPORT
  m.arcPath = 'gs://test-bucket/archive'
  await manager.submitMigrationJobs()
  expect(em.save).toHaveBeenCalledWith(BoxMigration, expect.objectContaining({ state: State.PENDING_ROLLBACK }))
  expect(jobs.createJob).not.toHaveBeenCalled()
})

it('requires outbound and migration capabilities together on a native IPv6 target', () => {
  const { box, source, m } = sourceBox()
  Object.assign(m, { archive: { sourceNativeId: 'disk' } })
  box.outboundDenyNet = ['2001:db8::1']
  const target = Object.assign(source, {
    id: 'b',
    draining: false,
    class: box.class,
    cpu: 8,
    memoryGiB: 32,
    diskGiB: 100,
    gpu: 0,
  })
  const { accepts } = migrationTargets(box)
  expect(accepts(target)).toBe(false)
  target.capabilities = ['checkpoint-migration-v2', 'extended-outbound']
  expect(accepts(target)).toBe(false)
  target.capabilities.push('extended_dual_stack')
  expect(accepts(target)).toBe(true)
  expect(restoreRequest(m, box)).toMatchObject({ outbound: { deny_net: ['2001:db8::1'] } })
  target.capabilities = ['extended-outbound', 'extended_dual_stack']
  expect(accepts(target)).toBe(false)
})

it('keeps migration rollback available when a target loses outbound support', async () => {
  const { manager, box, m, jobs } = sourceBox()
  box.outboundDenyNet = ['2001:db8::1']
  Object.assign(m, {
    state: State.PENDING_ROLLBACK,
    runnerId: 'b',
    targetSequence: 2,
    archive: { sourceNativeId: 'disk' },
  })
  await manager.submitRollbackJobs()
  expect(jobs.createJob).toHaveBeenCalledTimes(1)
  const payload = (jobs.createJob.mock.calls[0] as unknown[])[5]
  expect(payload).toMatchObject({ operationId: m.operationId, targetSequence: 2, targetBoxId: box.id })
  expect(payload).not.toHaveProperty('outbound')
})

it('keeps the source when there is no compatible target', async () => {
  const { manager, m, jobs } = sourceBox()
  Object.assign(m, {
    state: State.PENDING_IMPORT,
    archive: { sourceNativeId: 'disk' },
    arcPath: 'gs://test-bucket/archive',
  })
  await manager.submitMigrationJobs()
  expect(m.blockReason).toBe('No compatible target runner')
  expect(jobs.createJob).not.toHaveBeenCalled()
})
