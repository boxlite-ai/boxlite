/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { CheckpointJobReceiver } from './checkpoint-job-receiver.service'
import { Box } from '../entities/box.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Job } from '../entities/job.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxState } from '../enums/box-state.enum'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'

const jobId = '00000000-0000-4000-8000-000000000001'

const archiveMetadata = (checkpoint: Record<string, unknown>) =>
  JSON.stringify({
    checkpointId: checkpoint.id,
    exportJobId: checkpoint.exportJobId,
    sourceBoxId: checkpoint.sourceBoxId,
    arcPath: checkpoint.arcPath,
    sizeBytes: 1024,
    sha256: 'a'.repeat(64),
    pinnedImage: `image@sha256:${'b'.repeat(64)}`,
  })

function makeHarness() {
  const manager = {
    findOneBy: jest.fn(),
    findOne: jest.fn(),
    save: jest.fn(async (_entity: unknown, value: unknown) => value),
    insert: jest.fn().mockResolvedValue(undefined),
    update: jest.fn().mockResolvedValue(undefined),
    createQueryBuilder: jest.fn(() => {
      const builder = {
        update: jest.fn().mockReturnThis(),
        set: jest.fn().mockReturnThis(),
        where: jest.fn().mockReturnThis(),
        returning: jest.fn().mockReturnThis(),
        execute: jest.fn().mockResolvedValue({ affected: 1, raw: [{ updatedAt: new Date('2026-12-09T00:00:00Z') }] }),
      }
      return builder
    }),
  }
  const cache = { invalidateAndWait: jest.fn().mockResolvedValue(undefined) }
  const redis = { lpush: jest.fn().mockResolvedValue(1) }
  const service = new CheckpointJobReceiver(
    { transaction: async (callback: (manager: never) => Promise<unknown>) => callback(manager as never) } as any,
    cache as any,
    undefined as any,
    redis as any,
  )
  return { manager, cache, redis, service }
}

function completedExportJob(checkpoint: Record<string, unknown>): Job {
  const job = new Job({
    type: JobType.EXPORT_CHECKPOINT,
    runnerId: checkpoint.sourceRunnerId as string,
    resourceType: ResourceType.BOX,
    resourceId: checkpoint.sourceBoxId as string,
    status: JobStatus.COMPLETED,
  })
  job.id = jobId
  job.resultMetadata = archiveMetadata(checkpoint)
  return job
}

function makeSource(state: string) {
  const box = new Box('us-east', 'source')
  Object.assign(box, {
    id: 'box-1',
    organizationId: 'org-1',
    runnerId: 'runner-1',
    state,
    desiredState: state,
    pending: true,
  })
  return box
}

describe('CheckpointJobReceiver box snapshot invalidation', () => {
  const checkpoint = {
    id: 'cp-1',
    activeJobId: jobId,
    state: 'creating',
    sourceBoxId: 'box-1',
    sourceRunnerId: 'runner-1',
    sourceState: 'STOPPED',
    exportJobId: jobId,
    kind: 'disk',
    arcPath: 'archive/org-1/cp-1/archive.boxlite',
  }

  it('writes the pending:false projection through when the box row was cleared', async () => {
    const { manager, cache, redis, service } = makeHarness()
    const source = makeSource('STOPPED')
    const job = completedExportJob(checkpoint)
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Box) return source
      if (entity === Checkpoint) return checkpoint
      if (entity === BoxCheckpointState) return { boxId: source.id, activeJobId: job.id }
      return null
    })

    await service.handleJobCompletion(job)

    // The pending:false write is a monotonic-stamped queryBuilder update and
    // the write-through carries the DB-returned timestamp.
    const builder = manager.createQueryBuilder.mock.results[0].value
    expect(builder.set).toHaveBeenCalledWith({ pending: false, updatedAt: expect.any(Function) })
    expect(builder.where).toHaveBeenCalledWith('id = :id', { id: source.id })
    expect(cache.invalidateAndWait).toHaveBeenCalledTimes(1)
    expect(cache.invalidateAndWait).toHaveBeenCalledWith({
      id: source.id,
      organizationId: source.organizationId,
      name: source.name,
      runnerId: source.runnerId,
      state: source.state,
      desiredState: source.desiredState,
      pending: false,
      autoResume: source.autoResume,
      autoStop: source.autoStop,
      creationAdmission: source.creationAdmission,
      updatedAt: new Date('2026-12-09T00:00:00Z'),
    })
    // The projection must land before the runner notification: the LPUSH await
    // is the window where a concurrent STOP write-through would land.
    expect(cache.invalidateAndWait.mock.invocationCallOrder[0]).toBeLessThan(redis.lpush.mock.invocationCallOrder[0])
  })

  it('skips the box snapshot when the box row was not modified', async () => {
    const { manager, cache, service } = makeHarness()
    const source = makeSource('STARTED')
    const job = completedExportJob(checkpoint)
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Box) return source
      if (entity === Checkpoint) return checkpoint
      if (entity === BoxCheckpointState) return { boxId: source.id, activeJobId: job.id }
      return null
    })

    await service.handleJobCompletion(job)

    // Production writes the box through createQueryBuilder now; the stale
    // manager.update assertion would pass vacuously.
    expect(manager.createQueryBuilder).not.toHaveBeenCalled()
    expect(cache.invalidateAndWait).not.toHaveBeenCalled()
  })

  it('skips the box snapshot when the source box is missing', async () => {
    const { manager, cache, service } = makeHarness()
    const job = completedExportJob(checkpoint)
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Box) return null
      if (entity === Checkpoint) return checkpoint
      if (entity === BoxCheckpointState) return { boxId: 'box-1', activeJobId: job.id }
      return null
    })

    await service.handleJobCompletion(job)

    expect(cache.invalidateAndWait).not.toHaveBeenCalled()
  })
})

it('replaces an old failure code when the current checkpoint import fails', async () => {
  const { manager, service } = makeHarness()
  const box = Object.assign(makeSource(BoxState.RESTORING), { failureCode: 'invalid_argument' })
  const job = new Job({
    type: JobType.IMPORT_CHECKPOINT,
    runnerId: box.runnerId!,
    resourceType: ResourceType.BOX,
    resourceId: box.id,
    status: JobStatus.FAILED,
  })
  job.id = jobId
  job.errorMessage = 'Unclassified import failure'
  const operation = {
    id: 'op-1',
    checkpointId: 'cp-1',
    boxId: box.id,
    organizationId: box.organizationId,
    runnerId: box.runnerId,
    sequence: 1,
    state: 'pending',
  }
  manager.findOneBy.mockImplementation((entity: unknown) => (entity === Job ? job : operation))
  manager.findOne.mockImplementation((entity: unknown) => {
    if (entity === Box) return box
    if (entity === Checkpoint) return { id: 'cp-1', state: 'ready' }
    if (entity === BoxCheckpointState) return { boxId: box.id, activeJobId: job.id, sequence: 1 }
    if (entity === CheckpointOperation) return operation
    return null
  })

  await service.handleJobCompletion(job)

  const query = manager.createQueryBuilder.mock.results[0].value
  expect(query.set).toHaveBeenCalledWith(expect.objectContaining({ state: BoxState.ERROR, failureCode: null }))
})
