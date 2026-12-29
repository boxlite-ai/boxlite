/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { JobStateHandlerService } from './job-state-handler.service'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { recordBusinessEvent } from '../../common/utils/business-event.util'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, BOX_CREATE_TIMEOUT_ERROR_REASON } from '../constants/box.constants'

jest.mock('../../common/utils/business-event.util', () => ({ recordBusinessEvent: jest.fn() }))

describe('JobStateHandlerService business events', () => {
  const timing = {
    id: 'job-1',
    createdAt: new Date('2026-09-29T08:00:00.000Z'),
    startedAt: new Date('2026-09-29T08:00:01.000Z'),
    completedAt: new Date('2026-09-29T08:00:03.000Z'),
  }
  function makeService(
    desiredState: BoxDesiredState,
    failCreateBox?: jest.Mock,
    organizationId = 'org-1',
    completeCreateBox?: jest.Mock,
  ) {
    const box = { id: 'box-1', runnerId: 'runner-1', organizationId, desiredState }
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue(box),
      update: jest.fn().mockResolvedValue(undefined),
      failCreateBox: failCreateBox ?? jest.fn().mockResolvedValue(box),
      completeCreateBox: completeCreateBox ?? jest.fn().mockResolvedValue(box),
    } as any
    const redisLockProvider = { unlock: jest.fn().mockResolvedValue(undefined) } as any
    // A failed create or start asks for the pull failure's reason; pass the job's own through.
    const pullFailures = {
      reasonFor: jest.fn(async (_box: unknown, reason: string) => reason),
      isImageRelatedFailure: jest.fn().mockReturnValue(false),
    } as any
    return new JobStateHandlerService(boxRepository, redisLockProvider, {} as any, pullFailures, {} as any)
  }

  function job(type: JobType, status: JobStatus, errorMessage?: string): Job {
    return Object.assign(
      new Job({
        id: 'job-1',
        type,
        status,
        runnerId: 'runner-1',
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
        errorMessage,
      }),
      timing,
    )
  }

  beforeEach(() => jest.mocked(recordBusinessEvent).mockClear())

  it('records a failed CREATE_BOX job as a box.create exception', async () => {
    const service = makeService(BoxDesiredState.STARTED)

    await service.handleJobCompletion(job(JobType.CREATE_BOX, JobStatus.FAILED, 'image pull failed'))

    expect(recordBusinessEvent).toHaveBeenCalledWith({
      name: 'box.create',
      job: timing,
      occurredAt: timing.completedAt,
      eventId: expect.any(String),
      outcome: 'exception',
      correlationId: 'box-1',
      organizationId: 'org-1',
      exceptionType: 'runner_job_failed',
    })
  })

  // The failure copy persists whose words the reason carries: the runner's
  // own claim travels verbatim, marker included, for the cold path to gate on.
  it('records the runner claim and marker when a failed CREATE_BOX job is copied to the row', async () => {
    const failCreateBox = jest.fn()
    const service = makeService(BoxDesiredState.STARTED, failCreateBox)

    await service.handleJobCompletion(
      job(
        JobType.CREATE_BOX,
        JobStatus.FAILED,
        JSON.stringify({ recoverable: true, errorReason: 'pull failed: no space left on device' }),
      ),
    )

    expect(failCreateBox).toHaveBeenCalledWith(
      'box-1',
      'runner-1',
      expect.objectContaining({ state: BoxState.ERROR, recoverable: true, runnerReported: true }),
    )
  })

  it('records a completed START_BOX job as a box.start success', async () => {
    const service = makeService(BoxDesiredState.STARTED)

    await service.handleJobCompletion(job(JobType.START_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).toHaveBeenCalledWith({
      name: 'box.start',
      job: timing,
      occurredAt: timing.completedAt,
      eventId: expect.any(String),
      outcome: 'success',
      correlationId: 'box-1',
      organizationId: 'org-1',
    })
  })

  it('records a failed START_BOX job as a box.start exception', async () => {
    const service = makeService(BoxDesiredState.STARTED)

    await service.handleJobCompletion(job(JobType.START_BOX, JobStatus.FAILED, 'runner unreachable'))

    expect(recordBusinessEvent).toHaveBeenCalledWith({
      name: 'box.start',
      job: timing,
      occurredAt: timing.completedAt,
      eventId: expect.any(String),
      outcome: 'exception',
      correlationId: 'box-1',
      organizationId: 'org-1',
      exceptionType: 'runner_job_failed',
    })
  })

  it('records a completed DESTROY_BOX job as a box.delete success', async () => {
    const service = makeService(BoxDesiredState.DESTROYED)

    await service.handleJobCompletion(job(JobType.DESTROY_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).toHaveBeenCalledWith({
      name: 'box.delete',
      job: timing,
      occurredAt: timing.completedAt,
      eventId: expect.any(String),
      outcome: 'success',
      correlationId: 'box-1',
      organizationId: 'org-1',
    })
  })

  it('records a completed STOP_BOX job as a box.stop success', async () => {
    const service = makeService(BoxDesiredState.STOPPED)

    await service.handleJobCompletion(job(JobType.STOP_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).toHaveBeenCalledWith({
      name: 'box.stop',
      job: timing,
      occurredAt: timing.completedAt,
      eventId: expect.any(String),
      outcome: 'success',
      correlationId: 'box-1',
      organizationId: 'org-1',
    })
  })

  // Top-up stock has no requested event; its box.create pair is recorded when it is claimed.
  it('records nothing for a warm-pool top-up CREATE_BOX job', async () => {
    const service = makeService(
      BoxDesiredState.STARTED,
      jest.fn().mockResolvedValue(undefined),
      BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
    )

    await service.handleJobCompletion(job(JobType.CREATE_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  it('completes CREATE_BOX without a separate Box SELECT', async () => {
    const service = makeService(BoxDesiredState.STARTED)

    await service.handleJobCompletion(job(JobType.CREATE_BOX, JobStatus.COMPLETED))

    const boxRepository = (service as any).boxRepository
    expect(boxRepository.completeCreateBox).toHaveBeenCalledWith(
      'box-1',
      'runner-1',
      expect.objectContaining({ state: 'started', errorReason: null }),
    )
    expect(boxRepository.findOne).not.toHaveBeenCalled()
  })

  // The daemon version travels in the job's result metadata; recording it with
  // the STARTED state is what dashboard version filters read.
  it('carries the reported daemon version into the create completion write', async () => {
    const completeCreateBox = jest.fn().mockResolvedValue({ id: 'box-1', organizationId: 'org-1' })
    const service = makeService(BoxDesiredState.STARTED, jest.fn(), 'org-1', completeCreateBox)
    const created = job(JobType.CREATE_BOX, JobStatus.COMPLETED)
    created.resultMetadata = JSON.stringify({ daemonVersion: '2.4.1' })

    await service.handleJobCompletion(created)

    expect(completeCreateBox).toHaveBeenCalledWith(
      'box-1',
      'runner-1',
      expect.objectContaining({ state: 'started', errorReason: null, daemonVersion: '2.4.1' }),
    )
  })

  // The event claims the outcome was persisted, so a failed write must not emit it.
  it('records nothing when the box row cannot be written', async () => {
    const service = makeService(
      BoxDesiredState.STARTED,
      jest.fn(),
      'org-1',
      jest.fn().mockRejectedValue(new Error('conflict')),
    )

    await service.handleJobCompletion(job(JobType.CREATE_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  // An ineligible box (wrong desired state or pending flag) yields no updated
  // row; treating that as a completed create would emit an event for a Box that
  // is still pending.
  it('records nothing when the box is not eligible for CREATE_BOX completion', async () => {
    const service = makeService(BoxDesiredState.STARTED, jest.fn(), 'org-1', jest.fn().mockResolvedValue(null))

    await service.handleJobCompletion(job(JobType.CREATE_BOX, JobStatus.COMPLETED))

    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })
})

describe('JobStateHandlerService delayed CREATE_BOX completion (cold path)', () => {
  beforeEach(() => jest.mocked(recordBusinessEvent).mockClear())

  function completedCreateJob(daemonVersion?: string): Job {
    const created = Object.assign(
      new Job({
        id: 'job-1',
        type: JobType.CREATE_BOX,
        status: JobStatus.COMPLETED,
        runnerId: 'runner-1',
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
      }),
      { createdAt: new Date('2026-09-29T08:00:00.000Z'), completedAt: new Date('2026-09-29T08:00:03.000Z') },
    )
    if (daemonVersion) created.resultMetadata = JSON.stringify({ daemonVersion })
    return created
  }

  function makeColdPathService(coldBox: Record<string, unknown>) {
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue(coldBox),
      update: jest.fn().mockResolvedValue(undefined),
      completeCreateBox: jest.fn().mockResolvedValue(null),
      recoverFromCreateTimeout: jest
        .fn()
        .mockResolvedValue({ id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }),
      recoverFromReconciliationError: jest
        .fn()
        .mockResolvedValue({ id: 'box-1', organizationId: 'org-1', state: BoxState.STARTED }),
    } as any
    const redisLockProvider = { unlock: jest.fn().mockResolvedValue(undefined) } as any
    const pullFailures = {
      reasonFor: jest.fn(async (_box: unknown, reason: string) => reason),
      isImageRelatedFailure: jest.fn().mockReturnValue(false),
    } as any
    return {
      service: new JobStateHandlerService(boxRepository, redisLockProvider, {} as any, pullFailures, {} as any),
      boxRepository,
    }
  }

  // A startup-timeout marks the box ERROR while its job stays PENDING; the
  // runner claims and finishes it later, the completion whitelist rejects the
  // ERROR row, and without this rescue the box stays ERROR while its VM runs.
  it('recovers a create-timeout ERROR box and records the job outcome', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromCreateTimeout).toHaveBeenCalledWith('box-1', 'runner-1', '2.4.1')
    expect(recordBusinessEvent).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'box.create', outcome: 'success', correlationId: 'box-1' }),
    )
  })

  it('recovers without a daemon version when the job reports none', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob())

    expect(boxRepository.recoverFromCreateTimeout).toHaveBeenCalledWith('box-1', 'runner-1', undefined)
    expect(recordBusinessEvent).toHaveBeenCalledWith(expect.objectContaining({ name: 'box.create' }))
  })

  // The timeout fired on runner-1's box but the row now points at runner-2:
  // recovering would mark a box started on a runner that never reported it.
  it('skips recovery when the box was reassigned to another runner', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      runnerId: 'runner-2',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  // A stalled start beat the completion to the row. No state write, so no state
  // events and no activity — only the metadata the completion carries.
  it('backfills the reported daemon version onto an already-STARTED box', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      runnerId: 'runner-1',
      daemonVersion: undefined,
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.update).toHaveBeenCalledWith(
      'box-1',
      expect.objectContaining({ updateData: { daemonVersion: '2.4.1' } }),
    )
    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'box.create', outcome: 'success', correlationId: 'box-1' }),
    )
  })

  it('leaves an already-STARTED box untouched when it carries the same version', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      runnerId: 'runner-1',
      daemonVersion: '2.4.1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.update).not.toHaveBeenCalled()
    expect(recordBusinessEvent).toHaveBeenCalledWith(expect.objectContaining({ name: 'box.create' }))
  })

  it('leaves a destroy-intent timeout alone', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.DESTROYED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  // A non-timeout ERROR whose words are the control plane's is a rescue
  // candidate like a timeout: the guarded statement — state, intent, runner
  // match, `runnerReported` false — decides what a late CREATE_BOX completion
  // may start, not the reason string.
  it('recovers a non-timeout ERROR marked with the control plane’s words', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: 'Failed to create box',
      runnerReported: false,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).toHaveBeenCalledWith('box-1', 'runner-1', '2.4.1')
    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'box.create', outcome: 'success', correlationId: 'box-1' }),
    )
  })

  /**
   * A reconciliation pass hit a transient failure answering the runner and
   * marked the box ERROR (the sync write's marker — the words kept as this
   * control plane's, `runnerReported` false) without touching its
   * still-PENDING job. The runner finished that job late: the completion is
   * dropped unless the cold path recovers the row.
   */
  it('recovers a reconciliation-marked ERROR box whose CREATE_BOX job finished late', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: 'connect ECONNREFUSED 10.0.0.8:443',
      recoverable: true,
      runnerReported: false,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).toHaveBeenCalledWith('box-1', 'runner-1', '2.4.1')
    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'box.create', outcome: 'success', correlationId: 'box-1' }),
    )
  })

  // A create the runner itself reported failed carries the runner's claim, not
  // the sync write's marker pair: the box really failed, and no completion
  // rewrite. The claim can even say recoverable — billing must not start.
  it('does not recover an ERROR box a runner failure marked, even when the runner claimed recoverable', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: 'Failed to pull image quay.io/acme/app: registry refused the pull',
      recoverable: true,
      runnerReported: true,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).not.toHaveBeenCalled()
    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  // A create the runner itself reported failed carries the runner's claim,
  // never the sync write's marker — whatever the claim says. Even an
  // unrecoverable claim is the runner's words, and no completion rewrite.
  it('does not recover an ERROR box a runner failure marked, even when the runner claimed unrecoverable', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: 'Failed to pull image quay.io/acme/app: registry refused the pull',
      recoverable: false,
      runnerReported: true,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).not.toHaveBeenCalled()
    expect(boxRepository.recoverFromCreateTimeout).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  it('skips the reconciliation rescue when the box was reassigned to another runner', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: 'connect ECONNREFUSED 10.0.0.8:443',
      recoverable: true,
      runnerId: 'runner-2',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })

  it('leaves a stop-intent reconciliation ERROR alone', async () => {
    const { service, boxRepository } = makeColdPathService({
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STOPPED,
      errorReason: 'connect ECONNREFUSED 10.0.0.8:443',
      recoverable: true,
      runnerId: 'runner-1',
    })

    await service.handleJobCompletion(completedCreateJob('2.4.1'))

    expect(boxRepository.recoverFromReconciliationError).not.toHaveBeenCalled()
    expect(recordBusinessEvent).not.toHaveBeenCalled()
  })
})
