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
      capabilities: ['checkpoint-migration'],
    },
  )
  const query = { innerJoin: () => query, where: () => query, getExists: async () => true }
  const manager = {
    findOne: async (entity: unknown) => (entity === Box ? box : entity === Runner ? target : migration),
    createQueryBuilder: () => query,
    update: jest.fn(),
    save: jest.fn(),
  }
  const cache = { invalidate: jest.fn() }
  const receiver = new BoxMigrationJobReceiver({ transaction: (f: Function) => f(manager) } as any, cache as any)
  const job = new Job({
    id: 'job',
    type: JobType.IMPORT_BOX,
    runnerId: 'B',
    status: JobStatus.COMPLETED,
    resourceType: ResourceType.BACKUP,
    resourceId: box.id,
    payload: JSON.stringify({ operationId: 'move' }),
  })
  return { receiver, job, migration, box, target, manager, cache }
}

describe('migration ownership', () => {
  it('keeps ownership on the source when the target reports success without an import receipt', async () => {
    const { receiver, job, manager, migration } = importReceipt()
    await receiver.handleJobCompletion(job)
    expect(manager.update).not.toHaveBeenCalled()
    expect(migration.state).toBe(State.PENDING_ROLLBACK)
  })

  it.each([
    { operationId: 'old', targetSequence: 2, nativeId: 'disk' },
    { operationId: 'move', targetSequence: 1, nativeId: 'disk' },
    { operationId: 'move', targetSequence: 2, nativeId: '' },
  ])('rejects an unmatched restore receipt %j', async (result) => {
    const { receiver, job, manager, migration } = importReceipt()
    job.resultMetadata = JSON.stringify(result)
    await receiver.handleJobCompletion(job)
    expect(manager.update).not.toHaveBeenCalled()
    expect(migration.state).toBe(State.PENDING_ROLLBACK)
  })

  it.each(['job', 'runner', 'operation'])('ignores a callback for another %s', async (mismatch) => {
    const { receiver, job, manager } = importReceipt()
    if (mismatch === 'job') job.id = 'previous'
    if (mismatch === 'runner') job.runnerId = 'C'
    if (mismatch === 'operation') job.payload = JSON.stringify({ operationId: 'previous' })
    await receiver.handleJobCompletion(job)
    expect(manager.update).not.toHaveBeenCalled()
    expect(manager.save).not.toHaveBeenCalled()
  })

  it('commits once and invalidates the cached owner after the transaction', async () => {
    const { receiver, job, manager, migration, cache } = importReceipt()
    job.resultMetadata = JSON.stringify({ operationId: 'move', targetSequence: 2, nativeId: 'new-disk' })
    await receiver.handleJobCompletion(job)
    await receiver.handleJobCompletion(job)
    expect(manager.update).toHaveBeenCalledWith(Box, 'box', { runnerId: 'B' })
    expect(manager.update).toHaveBeenCalledTimes(1)
    expect(cache.invalidate).toHaveBeenCalledTimes(1)
    expect(migration.state).toBe(State.PENDING_DISCARD_EXPORTED)
  })
})
