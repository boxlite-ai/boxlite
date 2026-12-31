/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { CheckpointJobReceiver } from './checkpoint-job-receiver.service'
import { Box } from '../entities/box.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { Job } from '../entities/job.entity'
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

function makeHarness(arms: unknown[][] = []) {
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
  const builders: Array<Record<string, any>> = []
  const service = new CheckpointJobReceiver(
    {
      transaction: async (callback: (manager: never) => Promise<unknown>) => callback(manager as never),
      getRepository: () => ({
        createQueryBuilder: () => {
          const arm = arms[builders.length] ?? []
          const builder = {
            innerJoin: jest.fn().mockReturnThis(),
            leftJoin: jest.fn().mockReturnThis(),
            where: jest.fn().mockReturnThis(),
            andWhere: jest.fn().mockReturnThis(),
            orderBy: jest.fn().mockReturnThis(),
            limit: jest.fn().mockReturnThis(),
            getMany: jest.fn().mockResolvedValue(arm),
          }
          builders.push(builder)
          return builder
        },
      }),
    } as any,
    cache as any,
    undefined as any,
    redis as any,
  )
  return { manager, cache, redis, service, builders }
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
    environment: { outboundEnabled: true },
    sourceCpuModel: 'Intel Xeon',
    sourceCpuFingerprint: 'fp-1',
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
    expect(checkpoint.sourceCpuModel).toBe('Intel Xeon')
    expect(checkpoint.sourceCpuFingerprint).toBe('fp-1')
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

function terminalJob(id: string, completedAt: string | null): Job {
  const job = new Job({
    type: JobType.EXPORT_CHECKPOINT,
    runnerId: 'runner-1',
    resourceType: ResourceType.BOX,
    resourceId: 'box-1',
    status: JobStatus.COMPLETED,
  })
  job.id = id
  job.completedAt = completedAt === null ? null : new Date(completedAt)
  return job
}

describe('CheckpointJobReceiver reconcile sweep', () => {
  it('drives each arm from its own pending side and replays the merge in completedAt order', async () => {
    const oldest = terminalJob('job-old', '2026-12-14T00:00:00Z')
    const middle = terminalJob('job-mid', '2026-12-14T01:00:00Z')
    const newest = terminalJob('job-new', '2026-12-14T02:00:00Z')
    const undated = terminalJob('job-undated', null)
    const { service, builders } = makeHarness([[oldest, newest, undated], [middle]])

    const replay = jest.spyOn(service as any, 'handleJobCompletion').mockResolvedValue(undefined)
    await service.reconcile()

    expect(builders).toHaveLength(2)
    // The capture arm probes checkpoints by their active job; the use arm
    // probes operations by their job. Both cap the scan at the batch size.
    expect(builders[0].innerJoin).toHaveBeenCalledWith(Checkpoint, 'checkpoint', 'checkpoint."activeJobId" = job.id')
    expect(builders[0].where).toHaveBeenCalledWith('checkpoint.state = :captureState', { captureState: 'creating' })
    expect(builders[0].andWhere).toHaveBeenCalledWith('job.status IN (:...statuses)', {
      statuses: ['COMPLETED', 'FAILED'],
    })
    expect(builders[0].limit).toHaveBeenCalledWith(100)
    expect(builders[1].innerJoin).toHaveBeenCalledWith(CheckpointOperation, 'operation', 'operation."jobId" = job.id')
    expect(builders[1].where).toHaveBeenCalledWith('operation.state = :useState', { useState: 'pending' })
    expect(builders[1].andWhere).toHaveBeenCalledWith('job.status IN (:...statuses)', {
      statuses: ['COMPLETED', 'FAILED'],
    })
    expect(builders[1].limit).toHaveBeenCalledWith(100)
    expect(builders[0].orderBy).toHaveBeenCalledWith('job.completedAt', 'ASC')
    expect(builders[1].orderBy).toHaveBeenCalledWith('job.completedAt', 'ASC')
    // Match PostgreSQL's completedAt ASC NULLS LAST across both arms.
    expect(replay.mock.calls.map(([job]) => (job as Job).id)).toEqual(['job-old', 'job-mid', 'job-new', 'job-undated'])
  })

  it('dedupes a job that both arms return and caps the replay at the batch size', async () => {
    const shared = terminalJob('job-shared', '2026-12-14T00:00:00Z')
    const older = terminalJob('job-old', '2026-12-13T00:00:00Z')
    const { service } = makeHarness([[shared], [shared, older]])

    const replay = jest.spyOn(service as any, 'handleJobCompletion').mockResolvedValue(undefined)
    await service.reconcile()

    // completedAt ASC puts the 2026-12-13 job before the 2026-12-14 one.
    expect(replay.mock.calls.map(([job]) => (job as Job).id)).toEqual(['job-old', 'job-shared'])
  })

  it('replays nothing when both pending sides are empty', async () => {
    const { service, builders } = makeHarness([[], []])

    const replay = jest.spyOn(service as any, 'handleJobCompletion').mockResolvedValue(undefined)
    await service.reconcile()

    expect(builders).toHaveLength(2)
    expect(replay).not.toHaveBeenCalled()
  })
})

describe('CheckpointJobReceiver failed job logging', () => {
  const makeCheckpoint = (overrides: Record<string, unknown> = {}) => ({
    id: 'cp-fail-1',
    activeJobId: jobId as string | null,
    state: 'creating',
    sourceBoxId: 'box-1',
    sourceRunnerId: 'runner-1',
    sourceCpuModel: 'Intel Xeon',
    sourceCpuFingerprint: 'fp-1',
    sourceState: 'STOPPED',
    exportJobId: jobId,
    kind: 'disk',
    arcPath: 'archive/org-1/cp-fail-1/archive.boxlite',
    errorReason: null as string | null,
    ...overrides,
  })

  it('logs a sanitized runner error when EXPORT_CHECKPOINT fails', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const prefix =
      'FILESTORE_VOLUME_PREPARE_FAILED: failed to prepare filestore volume volume-1 on instance ml-scratch for box box-1'
    const rawError = `${prefix}: mount target mismatch at /mnt/boxlite-filestore-ml-scratch: mounted source "10.0.0.7:/vol1", requested source "10.0.0.9:/vol2"`
    const job = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: checkpoint.sourceBoxId,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(checkpoint.state).toBe('failed')
    expect(checkpoint.activeJobId).toBeNull()
    expect(checkpoint.errorReason).toBe('Checkpoint export failed')
    expect(warnSpy).toHaveBeenCalledTimes(1)
    expect(warnSpy).toHaveBeenCalledWith({
      event: 'checkpoint_job_failed',
      checkpointId: checkpoint.id,
      jobId: job.id,
      jobType: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      status: JobStatus.FAILED,
      errorReason: 'Checkpoint export failed',
      failureCode: null,
      errorMessage: prefix,
    })
    const logged = JSON.stringify(warnSpy.mock.calls[0][0])
    expect(logged).not.toContain('10.0.0.7')
    expect(logged).not.toContain('/vol1')
    expect(logged).not.toContain('/mnt/')
  })

  it('redacts host paths, bucket URIs, and object keys from S3ArchiveStore.Upload failures', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage:
        'failed to upload /var/lib/boxlite/tmp/ckpt.boxlite to s3://prod-bucket/org-1/box-1/ckpt.boxlite: AccessDenied',
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry).toMatchObject({
      event: 'checkpoint_job_failed',
      checkpointId: checkpoint.id,
      jobId: job.id,
      jobType: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      status: JobStatus.FAILED,
      errorReason: 'Checkpoint upload failed',
      failureCode: null,
    })
    expect(checkpoint.errorReason).toBe('Checkpoint upload failed')
    expect(entry.errorMessage).toContain('AccessDenied')
    expect(entry.errorMessage).not.toContain('/var/lib/boxlite')
    expect(entry.errorMessage).not.toContain('prod-bucket')
    expect(entry.errorMessage).not.toContain('s3://')
    expect(entry.errorMessage).not.toContain('org-1/box-1')
  })

  it.each([
    [
      'relative arcPath',
      'failed to upload /tmp/ckpt.boxlite to checkpoints/org-2/ckpt.boxlite: deadline exceeded',
      ['checkpoints/org-2', '/tmp/ckpt.boxlite'],
    ],
    [
      'gs URI',
      'failed to upload /var/lib/boxlite/tmp/ckpt.boxlite to gs://prod-gcs-bucket/org-2/ckpt.boxlite: deadline exceeded',
      ['/var/lib/boxlite', 'prod-gcs-bucket', 'gs://', 'org-2/ckpt.boxlite'],
    ],
  ])('redacts paths and object prefixes from GCSArchiveStore.Upload failures (%s)', async (_label, rawError, leaks) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry.failureCode).toBeNull()
    expect(entry.errorMessage).toContain('deadline exceeded')
    expect(checkpoint.errorReason).toBe('Checkpoint upload failed: upload timed out')
    for (const leak of leaks) {
      expect(entry.errorMessage).not.toContain(leak)
      expect(checkpoint.errorReason).not.toContain(leak)
    }
  })

  it('logs failureCode, redacts remaining URIs/paths/credentials, and truncates long summaries', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: checkpoint.sourceBoxId,
      status: JobStatus.FAILED,
      errorMessage: JSON.stringify({
        recoverable: false,
        code: 'checkpoint_unsupported',
        errorReason:
          `unsupported: checkpoint disk generation unavailable bucket=prod-bucket key="org-1/secret" token:tok-123 ` +
          `https://storage.example.com/a/b /opt/boxlite/run/state.json ${'x'.repeat(260)}`,
      }),
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry.failureCode).toBe('checkpoint_unsupported')
    expect(entry.errorMessage).toContain('unsupported: checkpoint disk generation unavailable')
    expect(entry.errorMessage).not.toContain('prod-bucket')
    expect(entry.errorMessage).not.toContain('org-1/secret')
    expect(entry.errorMessage).not.toContain('tok-123')
    expect(entry.errorMessage).not.toContain('storage.example.com')
    expect(entry.errorMessage).not.toContain('/opt/boxlite')
    expect(entry.errorMessage.length).toBe(240)
    expect(checkpoint.errorReason).toBe('Checkpoint export failed: Box runtime state does not support full checkpoints')
  })

  it('redacts auth schemes, quoted values with spaces, single-segment paths, and arcPath keys', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage:
        'a/b error Authorization: Bearer DEMO_VALUE Authorization: Basic dXNlcjpwYXNz Authorization: Token tok-999 ' +
        'password="alpha beta" secret=\'foo bar\' /checkpoint.boxlite arcPath=checkpoints/org-2/ckpt.boxlite',
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry.failureCode).toBeNull()
    expect(entry.errorMessage).toContain('a/b error')
    for (const leak of [
      'DEMO_VALUE',
      'dXNlcjpwYXNz',
      'tok-999',
      'alpha',
      'beta',
      'foo',
      'bar',
      'checkpoint.boxlite',
      'checkpoints/org-2',
      'ckpt.boxlite',
    ]) {
      expect(entry.errorMessage).not.toContain(leak)
    }
  })

  it.each([
    ['gs URI with double-quoted password', 'arcPath="gs://bucket/key" password="alpha beta"'],
    ['s3 URI with single-quoted secret', 'arcPath="s3://bucket/key" secret=\'foo bar\''],
  ])('redacts quoted key-values containing URIs before URI stripping (%s)', async (_label, rawError) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry.failureCode).toBeNull()
    for (const leak of ['bucket', 'key', 'alpha', 'beta', 'foo', 'bar', 'gs://', 's3://']) {
      expect(entry.errorMessage).not.toContain(leak)
    }
    expect(checkpoint.errorReason).toBe('Checkpoint upload failed')
  })

  it.each([
    ['s3', 'failed to fetch s3://prod-bucket/org-1/ckpt.boxlite', ['s3://', 'prod-bucket', 'org-1', 'ckpt.boxlite']],
    ['gs', 'failed to fetch gs://prod-bucket/org-2/ckpt.boxlite', ['gs://', 'prod-bucket', 'org-2', 'ckpt.boxlite']],
  ])('redacts standalone %s URIs without upload/download verb', async (_scheme, rawError, leaks) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(warnSpy).toHaveBeenCalledTimes(1)
    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string }
    expect(entry.failureCode).toBeNull()
    expect(entry.errorMessage).toBe('failed to fetch [redacted-uri]')
    expect(checkpoint.errorReason).toBe('Checkpoint upload failed')
    for (const leak of leaks) {
      expect(entry.errorMessage).not.toContain(leak)
    }
  })

  it('logs null errorMessage when UPLOAD_CHECKPOINT fails without an error message', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage: null,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(checkpoint.state).toBe('failed')
    expect(checkpoint.activeJobId).toBeNull()
    expect(checkpoint.errorReason).toBe('Checkpoint upload failed')
    expect(warnSpy).toHaveBeenCalledTimes(1)
    expect(warnSpy).toHaveBeenCalledWith({
      event: 'checkpoint_job_failed',
      checkpointId: checkpoint.id,
      jobId: job.id,
      jobType: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      status: JobStatus.FAILED,
      errorReason: 'Checkpoint upload failed',
      failureCode: null,
      errorMessage: null,
    })
  })

  it.each([
    [
      'libkrun engine unsupported',
      'full memory checkpoint export is not supported by the libkrun engine',
      'Checkpoint export failed: full memory checkpoint export is not supported by the libkrun engine',
    ],
    [
      'firecracker engine unsupported',
      'full memory checkpoint export is not supported by the firecracker engine',
      'Checkpoint export failed: full memory checkpoint export is not supported by the firecracker engine',
    ],
    [
      'other engine unsupported',
      'full memory checkpoint export is not supported by the custom engine',
      'Checkpoint export failed: full memory checkpoint export is not supported by this Box engine',
    ],
    [
      'platform not enabled',
      'full memory checkpoint export is not enabled on this platform',
      'Checkpoint export failed: full memory checkpoint export is not enabled on this platform',
    ],
    [
      'nested virtualization unsupported',
      'full memory checkpoint export does not support nested virtualization',
      'Checkpoint export failed: full memory checkpoint export does not support nested virtualization',
    ],
    [
      'active hot mounts',
      'box has active hot mounts; unmount them before exporting',
      'Checkpoint export failed: full memory checkpoints do not support active hot mounts; unmount them before exporting',
    ],
    [
      'boxes with secrets',
      'full memory checkpoint export is not supported for boxes with secrets',
      'Checkpoint export failed: full memory checkpoints are not supported for Boxes with secrets',
    ],
    [
      'online memory resize pending',
      'cannot export checkpoint while online memory resize is pending',
      'Checkpoint export failed: online memory resize is pending or not converged',
    ],
    [
      'hotplug memory not converged',
      'hotplug memory is not converged',
      'Checkpoint export failed: online memory resize is pending or not converged',
    ],
    [
      'memory target differs from boot RAM',
      'persisted memory target 4096 MiB differs from boot RAM 2048 MiB',
      'Checkpoint export failed: online memory resize is pending or not converged',
    ],
    [
      'invalid VMM hotplug memory target',
      'invalid VMM hotplug memory target',
      'Checkpoint export failed: online memory resize is pending or not converged',
    ],
    [
      'box not running',
      'full memory checkpoint export requires a running box',
      'Checkpoint export failed: source Box must be running',
    ],
    [
      'source must be running',
      'checkpoint source must be running',
      'Checkpoint export failed: source Box must be running',
    ],
    [
      'shim process not alive',
      'shim process 12345 is not alive',
      'Checkpoint export failed: source Box must be running',
    ],
    [
      'running without shim PID',
      'box is running without a shim PID',
      'Checkpoint export failed: source Box must be running',
    ],
    [
      'source must be stopped',
      'checkpoint source must be stopped',
      'Checkpoint export failed: source Box must be stopped',
    ],
    [
      'source missing SHA-256 digest',
      'checkpoint source requires a recorded SHA-256 image build or an already pinned image',
      'Checkpoint export failed: source Box requires a pinned SHA-256 image digest',
    ],
    [
      'original VM launch',
      'checkpoint needs the original VM launch',
      'Checkpoint export failed: Box runtime state does not support full checkpoints',
    ],
    [
      'disk generation unavailable',
      'checkpoint disk generation unavailable',
      'Checkpoint export failed: Box runtime state does not support full checkpoints',
    ],
    [
      'VM resume failed',
      'VM resume failed after checkpoint capture',
      'Checkpoint export failed: VM resume failed after capture; stop the Box to recover',
    ],
    [
      'remains fenced as paused',
      'box remains fenced as paused',
      'Checkpoint export failed: VM resume failed after capture; stop the Box to recover',
    ],
    [
      'no space left on device',
      'write /var/lib/boxlite/ckpt: no space left on device',
      'Checkpoint export failed: insufficient disk space on runner',
    ],
    ['ENOSPC', 'failed to copy disk: ENOSPC', 'Checkpoint export failed: insufficient disk space on runner'],
    [
      'checkpoint cancelled',
      'checkpoint cancelled by caller',
      'Checkpoint export failed: checkpoint capture was cancelled',
    ],
    ['export timed out', 'export operation timed out', 'Checkpoint export failed: export timed out'],
  ])('maps allowlisted export rejection reason (%s)', async (_label, rawError, expectedReason) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: checkpoint.sourceBoxId,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(checkpoint.state).toBe('failed')
    expect(checkpoint.errorReason).toBe(expectedReason)
    expect(checkpoint.errorReason?.length).toBeLessThanOrEqual(240)
  })

  it.each([
    [JobType.EXPORT_CHECKPOINT, ResourceType.BOX, 'box-1', 'Checkpoint export failed', null],
    [JobType.EXPORT_CHECKPOINT, ResourceType.BOX, 'box-1', 'Checkpoint export failed', ''],
    [JobType.EXPORT_CHECKPOINT, ResourceType.BOX, 'box-1', 'Checkpoint export failed', '   \n  '],
    [
      JobType.EXPORT_CHECKPOINT,
      ResourceType.BOX,
      'box-1',
      'Checkpoint export failed',
      'The database is temporarily unavailable.',
    ],
    [
      JobType.EXPORT_CHECKPOINT,
      ResourceType.BOX,
      'box-1',
      'Checkpoint export failed',
      'MaxRetriesPerRequestError: Reached the max retries per request limit',
    ],
    [
      JobType.EXPORT_CHECKPOINT,
      ResourceType.BOX,
      'box-1',
      'Checkpoint export failed',
      'timeout exceeded when trying to connect',
    ],
    [
      JobType.EXPORT_CHECKPOINT,
      ResourceType.BOX,
      'box-1',
      'Checkpoint export failed',
      'dial tcp4: lookup db.internal: i/o timeout',
    ],
    [
      JobType.EXPORT_CHECKPOINT,
      ResourceType.BOX,
      'box-1',
      'Checkpoint export failed',
      'connect ECONNREFUSED 10.0.0.7:5432',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      JSON.stringify({ access_token: 'secret-value', bucket: 'prod-bucket' }),
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      '[1,"deadline exceeded","example"]',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      'upstream: ["deadline exceeded"]',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      'upstream: [null,"example"]',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      'upstream: ["]","example"]',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      '{"recoverable":false,"errorReason":"[1,\\"deadline exceeded\\",\\"example\\"]"}',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      'Proxy-Authorization: Negotiate EXAMPLE X-API-Key=xapikey123 Authorization: AWS4-HMAC-SHA256 Credential=AKIA',
    ],
    [
      JobType.UPLOAD_CHECKPOINT,
      ResourceType.CHECKPOINT,
      'cp-fail-1',
      'Checkpoint upload failed',
      'failed to connect to rediss://:secretpw@10.0.0.5:6379/0',
    ],
  ])(
    'falls back to generic tenant errorReason for unknown, JSON, or dependency errors (%s, %j)',
    async (jobType, resourceType, resourceId, expectedReason, rawError) => {
      const { manager, service } = makeHarness()
      const checkpoint = makeCheckpoint()
      const job = new Job({
        type: jobType,
        runnerId: checkpoint.sourceRunnerId,
        resourceType,
        resourceId,
        status: JobStatus.FAILED,
        errorMessage: rawError,
      })
      job.id = jobId
      manager.findOneBy.mockResolvedValue(job)
      manager.findOne.mockImplementation((entity: unknown) => {
        if (entity === Checkpoint) return checkpoint
        return null
      })
      jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

      await service.handleJobCompletion(job)

      expect(checkpoint.state).toBe('failed')
      expect(checkpoint.errorReason).toBe(expectedReason)
      expect(checkpoint.errorReason).not.toContain('\0')
    },
  )

  it('preserves HEAD log redaction across multiline, oversized, NUL, and surrogate inputs', async () => {
    const { manager, service } = makeHarness()
    for (const [rawError, expectedLog] of [
      ['denied token="DEMO_VALUE\nmore"', 'denied token=[redacted]'],
      [`token="alpha beta ${'z'.repeat(4096)}"`, 'token=[redacted]'],
      ['{"recoverable":false,"errorReason":"a\\u0000token=DEMO"}', 'a token=[redacted]'],
      ['{"recoverable":false,"errorReason":"password=prefix\\u0000DEMO"}', 'password=[redacted]'],
      ['{"recoverable":false,"errorReason":"token=alpha\\u0000BETA"}', 'token=[redacted]'],
      [`${' '.repeat(4095)}😀`, '😀'],
    ] as const) {
      const checkpoint = makeCheckpoint()
      const job = new Job({
        type: JobType.UPLOAD_CHECKPOINT,
        runnerId: checkpoint.sourceRunnerId,
        resourceType: ResourceType.CHECKPOINT,
        resourceId: checkpoint.id,
        status: JobStatus.FAILED,
        errorMessage: rawError,
      })
      job.id = jobId
      manager.findOneBy.mockResolvedValue(job)
      manager.findOne.mockImplementation((entity: unknown) => {
        if (entity === Checkpoint) return checkpoint
        return null
      })
      const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)
      warnSpy.mockClear()

      await service.handleJobCompletion(job)

      const entry = warnSpy.mock.calls[0][0] as { errorMessage: string }
      expect(checkpoint.errorReason).toBe('Checkpoint upload failed')
      expect(entry.errorMessage).toBe(expectedLog)
      expect(entry.errorMessage).not.toMatch(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/)
    }
  })

  it.each([
    [
      'embedded JSON object containing closing brace and deadline exceeded',
      'upstream: {"a":"}","msg":"deadline exceeded"}',
      'Checkpoint upload failed',
    ],
    [
      'embedded redis JSON does not hide top-level deadline exceeded',
      'deadline exceeded details={"cache":"redis"}',
      'Checkpoint upload failed: upload timed out',
    ],
    [
      'database_error code overrides deadline exceeded text',
      '{"code":"database_error","errorReason":"deadline exceeded"}',
      'Checkpoint upload failed',
    ],
    [
      'engine_unavailable code overrides deadline exceeded text',
      '{"code":"engine_unavailable","errorReason":"deadline exceeded"}',
      'Checkpoint upload failed',
    ],
  ])('isolates embedded JSON and dependency codes during tenant classification (%s)', async (_label, raw, expected) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: checkpoint.id,
      status: JobStatus.FAILED,
      errorMessage: raw,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    expect(checkpoint.state).toBe('failed')
    expect(checkpoint.errorReason).toBe(expected)
  })

  it.each([
    ['decoded NUL in errorReason', '{"recoverable":false,"errorReason":"disk\\u0000full"}', null, 'disk full'],
    [
      'non-allowlisted colon code',
      '{"recoverable":false,"code":"X-API-Key:EXAMPLE","errorReason":"export rejected"}',
      null,
      'export rejected',
    ],
    [
      'NUL in code',
      '{"recoverable":false,"code":"X-API-Key=EXAMPLE\\u0000","errorReason":"export rejected"}',
      null,
      'export rejected',
    ],
    [
      'unknown JSON array in runnerReported envelope',
      '{"recoverable":false,"errorReason":"[1,\\"deadline exceeded\\",\\"example\\"]"}',
      null,
      null,
    ],
  ])('sanitizes failureCode, NUL bytes, and raw JSON envelopes (%s)', async (_label, rawError, code, log) => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: checkpoint.sourceBoxId,
      status: JobStatus.FAILED,
      errorMessage: rawError,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    const entry = warnSpy.mock.calls[0][0] as { failureCode: string | null; errorMessage: string | null }
    expect(checkpoint.errorReason).toBe('Checkpoint export failed')
    expect(entry.failureCode).toBe(code)
    expect(entry.errorMessage).toBe(log)
    expect(entry.errorMessage ?? '').not.toContain('\0')
  })

  it('keeps the invalid archive metadata reason for invalid export and mismatched upload metadata', async () => {
    const { manager, service } = makeHarness()
    const exportCheckpoint = makeCheckpoint()
    const badExport = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: exportCheckpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: exportCheckpoint.sourceBoxId,
      status: JobStatus.COMPLETED,
    })
    badExport.id = jobId
    badExport.resultMetadata = JSON.stringify({ invalid: true })
    manager.findOneBy.mockResolvedValue(badExport)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return exportCheckpoint
      return null
    })
    jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(badExport)
    expect(exportCheckpoint.state).toBe('failed')
    expect(exportCheckpoint.activeJobId).toBeNull()
    expect(exportCheckpoint.errorReason).toBe('Checkpoint job returned invalid archive metadata')

    const uploadCheckpoint = makeCheckpoint({
      archive: {
        checkpointId: 'cp-fail-1',
        exportJobId: jobId,
        sourceBoxId: 'box-1',
        arcPath: 'archive/org-1/cp-fail-1/archive.boxlite',
        sizeBytes: 1024,
        sha256: 'a'.repeat(64),
        pinnedImage: `image@sha256:${'b'.repeat(64)}`,
        kind: 'disk',
      },
    })
    const badUpload = new Job({
      type: JobType.UPLOAD_CHECKPOINT,
      runnerId: uploadCheckpoint.sourceRunnerId,
      resourceType: ResourceType.CHECKPOINT,
      resourceId: uploadCheckpoint.id,
      status: JobStatus.COMPLETED,
    })
    badUpload.id = jobId
    badUpload.resultMetadata = JSON.stringify({
      checkpointId: uploadCheckpoint.id,
      exportJobId: uploadCheckpoint.exportJobId,
      sourceBoxId: uploadCheckpoint.sourceBoxId,
      arcPath: uploadCheckpoint.arcPath,
      sizeBytes: 2048,
      sha256: 'c'.repeat(64),
      pinnedImage: `image@sha256:${'b'.repeat(64)}`,
    })
    manager.findOneBy.mockResolvedValue(badUpload)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return uploadCheckpoint
      return null
    })

    await service.handleJobCompletion(badUpload)
    expect(uploadCheckpoint.state).toBe('failed')
    expect(uploadCheckpoint.activeJobId).toBeNull()
    expect(uploadCheckpoint.errorReason).toBe('Checkpoint job returned invalid archive metadata')
  })

  it('truncates log summaries at 240 UTF-16 code units without splitting surrogate pairs', async () => {
    const { manager, service } = makeHarness()
    const checkpoint = makeCheckpoint()
    const job = new Job({
      type: JobType.EXPORT_CHECKPOINT,
      runnerId: checkpoint.sourceRunnerId,
      resourceType: ResourceType.BOX,
      resourceId: checkpoint.sourceBoxId,
      status: JobStatus.FAILED,
      errorMessage: `${'a'.repeat(239)}😀tail`,
    })
    job.id = jobId
    manager.findOneBy.mockResolvedValue(job)
    manager.findOne.mockImplementation((entity: unknown) => {
      if (entity === Checkpoint) return checkpoint
      return null
    })
    const warnSpy = jest.spyOn((service as any).logger, 'warn').mockImplementation(() => undefined)

    await service.handleJobCompletion(job)

    const entry = warnSpy.mock.calls[0][0] as { errorMessage: string }
    expect(checkpoint.errorReason).toBe('Checkpoint export failed')
    expect(entry.errorMessage.length).toBe(239)
    expect(entry.errorMessage).not.toMatch(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/)
  })
})
