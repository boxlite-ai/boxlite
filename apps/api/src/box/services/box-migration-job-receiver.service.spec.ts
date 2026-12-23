// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { BoxMigrationJobReceiver } from './box-migration-job-receiver.service'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Job } from '../entities/job.entity'
import { Runner } from '../entities/runner.entity'
import { BoxMigrationState as State } from '../enums/box-migration-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { ResourceType } from '../enums/resource-type.enum'

function importReceipt() {
  const box = Object.assign(new Box('us'), {
    id: 'box',
    name: 'parked',
    runnerId: 'A',
    state: BoxState.STOPPED,
    desiredState: BoxDesiredState.STOPPED,
    pending: false,
    updatedAt: new Date(),
  })
  const migration = Object.assign(new BoxMigration(), {
    boxId: box.id,
    operationId: 'move',
    runnerId: 'B',
    sourceRunnerId: 'A',
    activeJobId: 'job',
    state: State.PENDING_IMPORT,
    targetSequence: 2,
    updatedAt: box.updatedAt,
  })
  const target = Object.assign(
    new Runner({ region: 'us', name: 'b', apiKey: 'key', apiVersion: '2', cpu: 8, memoryGiB: 32, diskGiB: 100 }),
    {
      id: 'B',
      state: RunnerState.READY,
      capabilities: ['checkpoint-migration-v2'],
    },
  )
  const stampedAt = new Date(box.updatedAt.getTime() + 1)
  const query = {
    innerJoin: () => query,
    where: () => query,
    getExists: async () => true,
    update: jest.fn().mockReturnThis(),
    set: jest.fn().mockReturnThis(),
    returning: () => query,
    execute: async () => ({ raw: [{ updatedAt: stampedAt }] }),
  }
  const manager = {
    query: jest.fn().mockResolvedValue([]),
    findOne: async (entity: unknown) => (entity === Box ? box : entity === Runner ? target : migration),
    findOneBy: jest.fn().mockResolvedValue({ draining: true }),
    createQueryBuilder: () => query,
    save: jest.fn(),
  }
  const cache = { invalidateAndWait: jest.fn() }
  const db = { transaction: <T>(run: (em: typeof manager) => Promise<T>) => run(manager) }
  const receiver = new BoxMigrationJobReceiver(db as any, cache as any)
  const job = new Job({
    id: 'job',
    type: JobType.IMPORT_BOX,
    runnerId: 'B',
    status: JobStatus.COMPLETED,
    resourceType: ResourceType.BACKUP,
    resourceId: box.id,
    payload: JSON.stringify({ operationId: 'move' }),
  })
  return { receiver, job, migration, manager, query, cache, stampedAt, box, target }
}

describe('migration ownership', () => {
  it.each([
    [JobType.EXPORT_BOX, 'A'],
    [JobType.IMPORT_BOX, 'B'],
    [JobType.ROLLBACK_IMPORT_BOX, 'B'],
    [JobType.ROLLBACK_EXPORT_BOX, 'A'],
    [JobType.DISCARD_EXPORTED_BOX, 'A'],
    [JobType.EXPORT_CHECKPOINT, 'A'],
  ] as const)('ignores a late %s callback after completion', async (type, runnerId) => {
    const { receiver, job, migration, manager, query } = importReceipt()
    Object.assign(job, { type, runnerId })
    migration.state = State.COMPLETED
    await receiver.handleJobCompletion(job)
    expect(manager.save).not.toHaveBeenCalled()
    expect(query.update).not.toHaveBeenCalled()
  })

  it.each(['pending', 'lifecycle', 'removed'])('ignores a %s job without consuming the import', async (scenario) => {
    const { receiver, job, migration, manager } = importReceipt()
    if (scenario === 'pending') job.status = JobStatus.IN_PROGRESS
    if (scenario === 'lifecycle') job.resourceType = ResourceType.BOX
    if (scenario === 'removed') jest.spyOn(manager, 'findOne').mockResolvedValueOnce(null)
    await receiver.handleJobCompletion(job)
    expect(manager.save).not.toHaveBeenCalled()
    expect(migration.activeJobId).toBe(job.id)
  })

  it('rolls back a captured disk when the export receipt lacks its native identity', async () => {
    const { receiver, job, migration, manager } = importReceipt()
    const arcPath = 'gs://bucket/migrations/move/archive.boxlite'
    Object.assign(migration, { state: State.PENDING_EXPORT, exportJobId: job.id, runnerId: null, arcPath })
    job.type = JobType.EXPORT_BOX
    job.runnerId = 'A'
    job.resultMetadata = JSON.stringify({
      checkpointId: migration.operationId,
      exportJobId: job.id,
      sourceBoxId: job.resourceId,
      arcPath,
      kind: 'disk',
      sizeBytes: 17,
      sha256: 'a'.repeat(64),
      pinnedImage: 'app@sha256:' + 'b'.repeat(64),
    })
    await receiver.handleJobCompletion(job)
    expect(manager.save).toHaveBeenCalledWith(
      BoxMigration,
      expect.objectContaining({ state: State.PENDING_ROLLBACK, activeJobId: null, arcPath }),
    )
    expect(migration.archive).toBeFalsy()
    expect(migration.blockReason).toBe('Invalid migration export receipt')
  })

  it.each([
    [JobType.ROLLBACK_IMPORT_BOX, 'B', State.PENDING_ROLLBACK],
    [JobType.ROLLBACK_EXPORT_BOX, 'A', State.PENDING_ROLLBACK],
    [JobType.DISCARD_EXPORTED_BOX, 'A', State.PENDING_DISCARD_EXPORTED],
  ] as const)('retains cleanup work when %s fails', async (type, runnerId, state) => {
    const { receiver, job, migration, manager, cache } = importReceipt()
    const arcPath = 'gs://bucket/migrations/move/archive.boxlite'
    const target = type === JobType.ROLLBACK_EXPORT_BOX ? null : 'B'
    Object.assign(migration, { state, arcPath, runnerId: target })
    Object.assign(job, { type, runnerId, status: JobStatus.FAILED, errorMessage: 'cleanup failed' })
    await receiver.handleJobCompletion(job)
    expect(manager.save).toHaveBeenCalledWith(
      BoxMigration,
      expect.objectContaining({ state, arcPath, runnerId: target, activeJobId: null, blockReason: 'cleanup failed' }),
    )
    expect(cache.invalidateAndWait).not.toHaveBeenCalled()
  })

  it('rejects a valid receipt if the target lost privileged Box support', async () => {
    const { receiver, job, migration, query, box, target } = importReceipt()
    box.privileged = true
    target.supportsPrivileged = false
    job.resultMetadata = JSON.stringify({ operationId: 'move', targetSequence: 2, nativeId: 'disk' })
    await receiver.handleJobCompletion(job)
    expect(query.update).not.toHaveBeenCalled()
    expect(migration.state).toBe(State.PENDING_ROLLBACK)
  })

  it('keeps ownership on the source when the target reports success without an import receipt', async () => {
    const { receiver, job, query, migration } = importReceipt()
    await receiver.handleJobCompletion(job)
    expect(query.update).not.toHaveBeenCalled()
    expect(migration.state).toBe(State.PENDING_ROLLBACK)
  })

  it.each([
    { operationId: 'old', targetSequence: 2, nativeId: 'disk' },
    { operationId: 'move', targetSequence: 1, nativeId: 'disk' },
    { operationId: 'move', targetSequence: 2, nativeId: '' },
  ])('rejects an unmatched restore receipt %j', async (result) => {
    const { receiver, job, query, migration } = importReceipt()
    job.resultMetadata = JSON.stringify(result)
    await receiver.handleJobCompletion(job)
    expect(query.update).not.toHaveBeenCalled()
    expect(migration.state).toBe(State.PENDING_ROLLBACK)
    expect(migration.blockReason).toBe('Invalid migration import receipt')
  })

  it.each(['job', 'runner', 'operation'])('ignores a callback for another %s', async (mismatch) => {
    const { receiver, job, query, manager } = importReceipt()
    if (mismatch === 'job') job.id = 'previous'
    if (mismatch === 'runner') job.runnerId = 'C'
    if (mismatch === 'operation') job.payload = JSON.stringify({ operationId: 'previous' })
    await receiver.handleJobCompletion(job)
    expect(query.update).not.toHaveBeenCalled()
    expect(manager.save).not.toHaveBeenCalled()
  })

  it('commits once and invalidates the cached owner after the transaction', async () => {
    const { receiver, job, query, migration, cache, stampedAt } = importReceipt()
    job.resultMetadata = JSON.stringify({ operationId: 'move', targetSequence: 2, nativeId: 'new-disk' })
    await receiver.handleJobCompletion(job)
    await receiver.handleJobCompletion(job)
    expect(query.update).toHaveBeenCalledWith(Box)
    expect(query.set).toHaveBeenCalledWith({ runnerId: 'B', updatedAt: expect.any(Function) })
    expect(query.update).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'box', runnerId: 'B', updatedAt: stampedAt, state: BoxState.STOPPED }),
    )
    expect(migration.state).toBe(State.PENDING_DISCARD_EXPORTED)
  })
})
