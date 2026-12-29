/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { JobStateHandlerService } from './job-state-handler.service'
import { ImagePullFailureService } from '../../image/services/image-pull-failure.service'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BOX_CREATE_TIMEOUT_ERROR_REASON, BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { getStateChangeLockKey } from '../utils/lock-key.util'

describe('JobStateHandlerService migration job routing', () => {
  function makeService() {
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue(null),
      update: jest.fn().mockResolvedValue(undefined),
    } as any
    const redisLockProvider = {
      unlock: jest.fn().mockResolvedValue(undefined),
    } as any
    const boxMigrationJobReceiver = {
      handleJobCompletion: jest.fn().mockResolvedValue(undefined),
    } as any
    const checkpointJobReceiver = { handleJobCompletion: jest.fn().mockResolvedValue(undefined) } as any
    return {
      service: new JobStateHandlerService(
        boxRepository,
        redisLockProvider,
        boxMigrationJobReceiver,
        {
          reasonFor: jest.fn(async (_box: unknown, reason: string) => reason),
          isImageRelatedFailure: jest.fn().mockReturnValue(false),
        } as any,
        checkpointJobReceiver,
      ),
      redisLockProvider,
      boxMigrationJobReceiver,
      checkpointJobReceiver,
    }
  }

  it.each([JobType.EXPORT_CHECKPOINT, JobType.UPLOAD_CHECKPOINT, JobType.IMPORT_CHECKPOINT])(
    'routes %s to its owning receiver without unlocking another lifecycle operation',
    async (type) => {
      const h = makeService()
      const job = new Job({
        type,
        status: JobStatus.COMPLETED,
        runnerId: 'runner',
        resourceType: type === JobType.UPLOAD_CHECKPOINT ? ResourceType.CHECKPOINT : ResourceType.BOX,
        resourceId: 'resource',
      })
      await h.service.handleJobCompletion(job)
      expect(h.checkpointJobReceiver.handleJobCompletion).toHaveBeenCalledWith(job)
      expect(h.boxMigrationJobReceiver.handleJobCompletion).not.toHaveBeenCalled()
      expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
    },
  )

  // A migration receipt must preserve the BOX lifecycle lock.
  it.each([
    JobType.EXPORT_BOX,
    JobType.IMPORT_BOX,
    JobType.ROLLBACK_EXPORT_BOX,
    JobType.ROLLBACK_IMPORT_BOX,
    JobType.DISCARD_EXPORTED_BOX,
  ])('hands %s to the migration receiver and leaves the box state-change lock alone', async (type) => {
    const h = makeService()
    const job = new Job({
      id: 'job-1',
      type,
      status: JobStatus.COMPLETED,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })

    await h.service.handleJobCompletion(job)

    expect(h.boxMigrationJobReceiver.handleJobCompletion).toHaveBeenCalledWith(job)
    expect(h.redisLockProvider.unlock).not.toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })

  it('does not unlock another operation when a drain stop fails', async () => {
    const h = makeService()
    const job = new Job({
      type: JobType.STOP_BOX,
      runnerId: 'runner-1',
      status: JobStatus.FAILED,
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
      payload: JSON.stringify({ force: true, reason: 'runner_drain' }),
    })
    await h.service.handleJobCompletion(job)
    expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
  })

  it('still releases the state-change lock for a box lifecycle job', async () => {
    const h = makeService()
    const job = new Job({
      id: 'job-2',
      type: JobType.STOP_BOX,
      payload: JSON.stringify({ force: true }),
      status: JobStatus.COMPLETED,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })

    await h.service.handleJobCompletion(job)

    expect(h.boxMigrationJobReceiver.handleJobCompletion).not.toHaveBeenCalled()
    expect(h.redisLockProvider.unlock).toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })
})

describe('JobStateHandlerService failed pulls', () => {
  const BOX = {
    id: 'box-1',
    runnerId: 'runner-1',
    organizationId: 'org-1',
    image: 'quay.io/acme/app:v1',
    desiredState: 'started',
  }

  function makeService() {
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue({ ...BOX }),
      update: jest.fn().mockResolvedValue(undefined),
      failCreateBox: jest.fn().mockResolvedValue({ ...BOX }),
    } as any
    const imagePullFailureService = {
      reasonFor: jest.fn(async (_box: unknown, reason: string) => `explained: ${reason}`),
      isImageRelatedFailure: jest.fn().mockReturnValue(false),
    }
    const service = new JobStateHandlerService(
      boxRepository,
      { unlock: jest.fn().mockResolvedValue(undefined) } as any,
      { handleJobCompletion: jest.fn() } as any,
      imagePullFailureService as any,
      { handleJobCompletion: jest.fn() } as any,
    )
    return { service, boxRepository, imagePullFailureService }
  }

  const failed = (type: JobType, errorMessage = 'failed to pull manifest [MANIFEST_UNKNOWN]: manifest unknown') =>
    new Job({
      id: 'job-1',
      type,
      status: JobStatus.FAILED,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: BOX.id,
      errorMessage,
    })

  /**
   * Both are where a box pulls its image: creating, and starting one that was
   * created without starting. A failure in either records the explained reason.
   */
  it.each([JobType.CREATE_BOX, JobType.START_BOX])('records the explained reason for a failed %s', async (type) => {
    const h = makeService()

    await h.service.handleJobCompletion(failed(type))

    expect(h.imagePullFailureService.reasonFor).toHaveBeenCalledWith(
      expect.objectContaining({ id: BOX.id, image: BOX.image }),
      'failed to pull manifest [MANIFEST_UNKNOWN]: manifest unknown',
    )
  })

  it.each([JobType.CREATE_BOX, JobType.START_BOX])('classifies a registry refusal on extended %s', async (type) => {
    const box = { ...BOX, runnerId: 'runner-1', imageIsOrgOwned: true }
    const repository = {
      findOne: jest.fn().mockResolvedValue(box),
      updateWhere: jest.fn().mockResolvedValue(box),
    }
    const service = new JobStateHandlerService(
      repository as never,
      {} as never,
      {} as never,
      new ImagePullFailureService({} as never, {} as never),
      {} as never,
    )
    const errorReason = 'failed to pull manifest [UNAUTHORIZED]: authentication required'
    const report = JSON.stringify({ recoverable: false, errorReason })
    await service.settleStartup(failed(type, report), jest.fn())

    expect(repository.updateWhere.mock.calls[0][1].updateData).toMatchObject({
      state: BoxState.ERROR,
      failureCode: 'image_pull_failed',
      errorReason: expect.stringContaining('quay.io refused the pull'),
      runnerReported: true,
      recoverable: false,
    })
  })

  it('does not explain a pull against a Box that left the reporting Runner', async () => {
    const h = makeService()
    h.boxRepository.findOne.mockResolvedValue(null)
    h.boxRepository.updateWhere = jest.fn().mockResolvedValue(BOX)
    await expect(h.service.settleStartup(failed(JobType.CREATE_BOX), jest.fn())).rejects.toThrow(BoxConflictError)
    expect(h.boxRepository.findOne).toHaveBeenCalledWith(
      expect.objectContaining({ where: expect.objectContaining({ id: BOX.id, runnerId: 'runner-1', pending: true }) }),
    )
    expect(h.imagePullFailureService.reasonFor).not.toHaveBeenCalled()
    expect(h.boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  // The cold read above only feeds reasonFor; the CREATE_BOX failure lands
  // through the conditional-atomic failCreateBox, so a box that moved on
  // between the read and the write answers null and is left alone instead of
  // raising a conflict no redelivery can retry past.
  it('writes a failed CREATE_BOX through the conditional-atomic failCreateBox', async () => {
    const h = makeService()

    await h.service.handleJobCompletion(failed(JobType.CREATE_BOX))

    expect(h.boxRepository.failCreateBox).toHaveBeenCalledWith(
      BOX.id,
      'runner-1',
      expect.objectContaining({
        state: BoxState.ERROR,
        errorReason: 'explained: failed to pull manifest [MANIFEST_UNKNOWN]: manifest unknown',
        recoverable: expect.any(Boolean),
        runnerReported: expect.any(Boolean),
      }),
    )
    expect(h.boxRepository.update).not.toHaveBeenCalled()
  })

  it('writes a failed START_BOX through the optimistic update', async () => {
    const h = makeService()

    await h.service.handleJobCompletion(failed(JobType.START_BOX))

    expect(h.boxRepository.update).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          errorReason: 'explained: failed to pull manifest [MANIFEST_UNKNOWN]: manifest unknown',
          failureCode: 'image_pull_failed',
        }),
      }),
    )
    expect(h.boxRepository.failCreateBox).not.toHaveBeenCalled()
  })

  it('invalidates the organization catalog for an image-related CREATE_BOX failure', async () => {
    const h = makeService()
    const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
    h.imagePullFailureService.isImageRelatedFailure.mockReturnValue(true)
    const service = new JobStateHandlerService(
      h.boxRepository,
      { unlock: jest.fn().mockResolvedValue(undefined) } as any,
      { handleJobCompletion: jest.fn() } as any,
      h.imagePullFailureService as any,
      { handleJobCompletion: jest.fn() } as any,
      imageResolver as any,
    )

    await service.handleJobCompletion(failed(JobType.CREATE_BOX))

    expect(imageResolver.invalidateOrganization).toHaveBeenCalledWith('org-1')
  })

  it('does not invalidate the catalog for a non-image CREATE_BOX failure', async () => {
    const h = makeService()
    const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
    const service = new JobStateHandlerService(
      h.boxRepository,
      { unlock: jest.fn().mockResolvedValue(undefined) } as any,
      { handleJobCompletion: jest.fn() } as any,
      h.imagePullFailureService as any,
      { handleJobCompletion: jest.fn() } as any,
      imageResolver as any,
    )

    await service.handleJobCompletion(failed(JobType.CREATE_BOX))

    expect(h.imagePullFailureService.isImageRelatedFailure).toHaveBeenCalled()
    expect(imageResolver.invalidateOrganization).not.toHaveBeenCalled()
  })

  it.each([
    [JobType.START_BOX, 'started', { recoverable: false, code: 'invalid_state' }, 'invalid_state'],
    [JobType.STOP_BOX, 'stopped', { recoverable: true }, 'resource_exhausted'],
    [JobType.DESTROY_BOX, 'destroyed', { recoverable: false }, null],
  ] as const)('replaces a stale cause on failed %s', async (type, desiredState, report, failureCode) => {
    const h = makeService()
    h.boxRepository.findOne.mockResolvedValue({ ...BOX, desiredState, failureCode: 'image_pull_failed' })
    await h.service.handleJobCompletion(failed(type, JSON.stringify({ errorReason: 'failed', ...report })))
    expect(h.boxRepository.update.mock.calls[0][1].updateData.failureCode).toBe(failureCode)
  })

  it('leaves a failed stop alone, since stopping pulls nothing', async () => {
    const h = makeService()
    h.boxRepository.findOne.mockResolvedValue({ ...BOX, desiredState: 'stopped' })

    await h.service.handleJobCompletion(failed(JobType.STOP_BOX))

    expect(h.imagePullFailureService.reasonFor).not.toHaveBeenCalled()
  })
})

// The create request holds no state-change lock across its job, so the lock
// under that key when a CREATE_BOX completion arrives belongs to whichever
// lifecycle operation holds it now. Only a delivery that applied the
// completion releases it.
describe('JobStateHandlerService CREATE_BOX state-change lock', () => {
  function makeService(completeCreateBox: jest.Mock, box: Record<string, unknown> | null) {
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue(box),
      update: jest.fn().mockResolvedValue(undefined),
      failCreateBox: jest.fn().mockResolvedValue({ id: 'box-1', organizationId: 'org-1' }),
      completeCreateBox,
    } as any
    const redisLockProvider = { unlock: jest.fn().mockResolvedValue(undefined) } as any
    const pullFailures = {
      reasonFor: jest.fn(async (_box: unknown, reason: string) => reason),
      isImageRelatedFailure: jest.fn().mockReturnValue(false),
    }
    const service = new JobStateHandlerService(
      boxRepository,
      redisLockProvider,
      { handleJobCompletion: jest.fn() } as any,
      pullFailures as any,
      { handleJobCompletion: jest.fn() } as any,
    )
    return { service, boxRepository, redisLockProvider, pullFailures }
  }

  const create = (status: JobStatus, errorMessage?: string) =>
    new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
      status,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
      errorMessage,
    })

  it('releases the lock when the COMPLETED delivery writes the STARTED row', async () => {
    const h = makeService(jest.fn().mockResolvedValue({ id: 'box-1', organizationId: 'org-1' }), null)

    await h.service.handleJobCompletion(create(JobStatus.COMPLETED))

    expect(h.redisLockProvider.unlock).toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })

  it('releases the lock when the FAILED delivery writes the ERROR row', async () => {
    const h = makeService(jest.fn(), { id: 'box-1', organizationId: 'org-1', desiredState: 'started' })

    await h.service.handleJobCompletion(create(JobStatus.FAILED, 'create failed'))

    expect(h.boxRepository.failCreateBox).toHaveBeenCalledTimes(1)
    expect(h.redisLockProvider.unlock).toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })

  it('releases the lock when the delivery recovers the row into STARTED', async () => {
    const h = makeService(jest.fn().mockResolvedValue(null), {
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
      runnerId: 'runner-1',
    })
    h.boxRepository.recoverFromCreateTimeout = jest.fn().mockResolvedValue({ id: 'box-1', organizationId: 'org-1' })

    await h.service.handleJobCompletion(create(JobStatus.COMPLETED))

    expect(h.boxRepository.recoverFromCreateTimeout).toHaveBeenCalledTimes(1)
    expect(h.redisLockProvider.unlock).toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })

  // A late redelivery after another writer completed the box: the lock under
  // the key is no longer this job's to release.
  it('leaves the lock alone when a repeated COMPLETED delivery finds the box already STARTED', async () => {
    const h = makeService(jest.fn().mockResolvedValue(null), {
      id: 'box-1',
      organizationId: 'org-1',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      daemonVersion: '2.4.1',
    })
    const job = create(JobStatus.COMPLETED)
    job.resultMetadata = JSON.stringify({ daemonVersion: '2.4.1' })

    await h.service.handleJobCompletion(job)

    expect(h.boxRepository.update).not.toHaveBeenCalled()
    expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
  })

  it('leaves the lock alone when the box moved past the create before a FAILED delivery', async () => {
    const h = makeService(jest.fn(), { id: 'box-1', organizationId: 'org-1', desiredState: 'stopped' })

    await h.service.handleJobCompletion(create(JobStatus.FAILED, 'create failed'))

    expect(h.boxRepository.update).not.toHaveBeenCalled()
    expect(h.boxRepository.failCreateBox).not.toHaveBeenCalled()
    expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
  })

  it('leaves the lock alone when the completion write throws', async () => {
    const h = makeService(jest.fn().mockRejectedValue(new Error('connection reset')), null)

    await h.service.handleJobCompletion(create(JobStatus.COMPLETED))

    expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
  })

  // The row write landed, so the job's claim on the box ended with it, even
  // when an effect behind the write fails.
  it('still releases the lock when an effect after the ERROR write throws', async () => {
    const h = makeService(jest.fn(), { id: 'box-1', organizationId: 'org-1', desiredState: 'started' })
    h.pullFailures.isImageRelatedFailure.mockImplementation(() => {
      throw new Error('catalog lookup failed')
    })

    await h.service.handleJobCompletion(create(JobStatus.FAILED, 'create failed'))

    expect(h.boxRepository.failCreateBox).toHaveBeenCalledTimes(1)
    expect(h.redisLockProvider.unlock).toHaveBeenCalledWith(getStateChangeLockKey('box-1'))
  })
})

// The compensation trigger arms on every settled CREATE_BOX delivery whose box
// was not admitted at its own write: a delivery that lands the completion with
// the row still pending must schedule exactly once, an admitted row must not
// schedule at all, and a delivery whose cold read failed must keep the trigger
// alive — the job is terminal and will never call back again.
describe('JobStateHandlerService CREATE_BOX compensation trigger', () => {
  function makeService(overrides: {
    completeCreateBox?: jest.Mock
    coldBox?: Record<string, unknown> | null
    findOneError?: Error
  }) {
    const boxRepository = {
      findOne: overrides.findOneError
        ? jest.fn().mockRejectedValue(overrides.findOneError)
        : jest.fn().mockResolvedValue(overrides.coldBox ?? null),
      update: jest.fn().mockResolvedValue(undefined),
      completeCreateBox: overrides.completeCreateBox ?? jest.fn().mockResolvedValue(null),
    } as any
    const redisLockProvider = { unlock: jest.fn().mockResolvedValue(undefined) } as any
    const pullFailures = {
      reasonFor: jest.fn(async (_box: unknown, reason: string) => reason),
      isImageRelatedFailure: jest.fn().mockReturnValue(false),
    }
    const imageResolver = { invalidateOrganization: jest.fn().mockResolvedValue(undefined) }
    const creationCompensation = { onCreateSettled: jest.fn().mockResolvedValue(undefined) }
    const service = new JobStateHandlerService(
      boxRepository,
      redisLockProvider,
      { handleJobCompletion: jest.fn() } as any,
      pullFailures as any,
      { handleJobCompletion: jest.fn() } as any,
      imageResolver as any,
      creationCompensation as any,
    )
    return { service, boxRepository, redisLockProvider, pullFailures, creationCompensation }
  }

  const create = (status: JobStatus) =>
    new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
      status,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
      errorMessage: 'create failed',
    })

  it('schedules compensation once for a COMPLETED delivery that landed a pending row', async () => {
    const h = makeService({
      completeCreateBox: jest.fn().mockResolvedValue({ id: 'box-1', creationAdmission: 'pending' }),
    })

    await h.service.handleJobCompletion(create(JobStatus.COMPLETED))

    expect(h.creationCompensation.onCreateSettled).toHaveBeenCalledTimes(1)
    expect(h.creationCompensation.onCreateSettled).toHaveBeenCalledWith('box-1')
  })

  it('does not schedule compensation for an admitted row', async () => {
    const h = makeService({
      completeCreateBox: jest.fn().mockResolvedValue({ id: 'box-1', creationAdmission: 'admitted' }),
    })

    await h.service.handleJobCompletion(create(JobStatus.COMPLETED))

    expect(h.creationCompensation.onCreateSettled).not.toHaveBeenCalled()
  })

  it('still schedules compensation when the FAILED cold read throws', async () => {
    const h = makeService({ findOneError: new Error('connection reset') })

    await h.service.handleJobCompletion(create(JobStatus.FAILED))

    expect(h.creationCompensation.onCreateSettled).toHaveBeenCalledTimes(1)
    expect(h.redisLockProvider.unlock).not.toHaveBeenCalled()
  })
})

// The completion callback carries the digest a runner's create resolved, so a
// box that dies before the BoxSync tick can still pin its build. Same posture
// as ImageRegistrarService.onBoxStarted's curated arm: ref from the box row,
// sha256-shape refusal, first-write-wins upstream. Failure to pin never
// touches the completion itself — the box is STARTED and the tick stays the
// retry channel.
describe('JobStateHandlerService CREATE_BOX completion image pin', () => {
  const digest = 'sha256:' + 'a'.repeat(64)

  function makePinService(completedBox: Record<string, unknown>) {
    const boxRepository = {
      findOne: jest.fn().mockResolvedValue(null),
      update: jest.fn().mockResolvedValue(undefined),
      failCreateBox: jest.fn(),
      completeCreateBox: jest.fn().mockResolvedValue(completedBox),
    } as any
    const curatedImagePins = { remember: jest.fn().mockResolvedValue(undefined) }
    const service = new JobStateHandlerService(
      boxRepository,
      { unlock: jest.fn().mockResolvedValue(undefined) } as any,
      { handleJobCompletion: jest.fn() } as any,
      { reasonFor: jest.fn(), isImageRelatedFailure: jest.fn().mockReturnValue(false) } as any,
      { handleJobCompletion: jest.fn() } as any,
      undefined,
      undefined,
      curatedImagePins as any,
    )
    return { service, boxRepository, curatedImagePins }
  }

  const create = () =>
    new Job({
      id: 'job-1',
      type: JobType.CREATE_BOX,
      status: JobStatus.COMPLETED,
      runnerId: 'runner-1',
      resourceType: ResourceType.BOX,
      resourceId: 'box-1',
    })

  const box = {
    id: 'box-1',
    organizationId: 'org-1',
    runnerId: 'runner-1',
    image: 'ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0',
    imageIsOrgOwned: false,
    creationAdmission: 'admitted',
    state: 'started',
    desiredState: 'started',
  }

  it('pins the resolved digest for the creating runner', async () => {
    const h = makePinService(box)

    await h.service.handleJobCompletion(create(), digest)

    expect(h.curatedImagePins.remember).toHaveBeenCalledWith('runner-1', box.image, digest)
  })

  it('pins an extended creation only after its transaction commits', async () => {
    const h = makePinService(box)
    h.boxRepository.updateWhere = jest.fn().mockRejectedValueOnce(new Error('rollback')).mockResolvedValue(box)
    const settle = () => h.service.settleStartup(create(), jest.fn(), digest)
    await expect(settle()).rejects.toThrow('rollback')
    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
    await settle()
    expect(h.curatedImagePins.remember).toHaveBeenCalledWith('runner-1', box.image, digest)
  })

  it('pins nothing when the callback carries no digest', async () => {
    const h = makePinService(box)

    await h.service.handleJobCompletion(create())

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
  })

  it('pins nothing for an org-owned image', async () => {
    const h = makePinService({ ...box, imageIsOrgOwned: true })

    await h.service.handleJobCompletion(create(), digest)

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
  })

  it('pins nothing for a box without a runner', async () => {
    const h = makePinService({ ...box, runnerId: null })

    await h.service.handleJobCompletion(create(), digest)

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
  })

  it('refuses a digest of any shape other than sha256', async () => {
    const h = makePinService(box)

    await h.service.handleJobCompletion(create(), 'not-a-digest')

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
    // The completion itself still applied: the box is STARTED regardless.
    expect(h.boxRepository.completeCreateBox).toHaveBeenCalledTimes(1)
  })

  it('keeps the completion applied when the pin write fails', async () => {
    const h = makePinService(box)
    h.curatedImagePins.remember = jest.fn().mockRejectedValue(new Error('redis down'))

    await expect(h.service.handleJobCompletion(create(), digest)).resolves.toBeUndefined()

    expect(h.boxRepository.completeCreateBox).toHaveBeenCalledTimes(1)
  })

  // pinCreatedBoxImage runs before the unassigned-organization guard: warm-pool
  // stock boxes are the main source of curated creations, so they pin like any
  // other box. This test locks that order — moving the pin inside the guard
  // would silently stop warm-pool pins behind a green suite.
  it('pins warm-pool boxes too', async () => {
    const h = makePinService({ ...box, organizationId: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION })

    await h.service.handleJobCompletion(create(), digest)

    expect(h.curatedImagePins.remember).toHaveBeenCalledWith('runner-1', box.image, digest)
  })

  it('pins nothing on a FAILED callback even when it carries a digest', async () => {
    const h = makePinService(box)
    h.boxRepository.findOne = jest.fn().mockResolvedValue(box)

    await h.service.handleJobCompletion(
      new Job({
        id: 'job-1',
        type: JobType.CREATE_BOX,
        status: JobStatus.FAILED,
        runnerId: 'runner-1',
        resourceType: ResourceType.BOX,
        resourceId: 'box-1',
      }),
      digest,
    )

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
  })

  // A box recovered from a create timeout was stuck ERROR for the whole
  // activity window; its digest used to be dropped here, leaving only the tick
  // as the pin channel. The recovery arms now pin with the row already in hand.
  it('pins on the cold path when the completion recovers a create timeout', async () => {
    const h = makePinService(null)
    h.boxRepository.findOne = jest.fn().mockResolvedValue({
      id: 'box-1',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      image: box.image,
      imageIsOrgOwned: false,
      state: BoxState.ERROR,
      desiredState: BoxDesiredState.STARTED,
      errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON,
    })
    h.boxRepository.recoverFromCreateTimeout = jest.fn().mockResolvedValue({
      id: 'box-1',
      organizationId: 'org-1',
      runnerId: 'runner-1',
      image: box.image,
      imageIsOrgOwned: false,
    })

    await h.service.handleJobCompletion(create(), digest)

    expect(h.boxRepository.recoverFromCreateTimeout).toHaveBeenCalledTimes(1)
    expect(h.curatedImagePins.remember).toHaveBeenCalledWith('runner-1', box.image, digest)
  })

  // A box that already STARTED via a stalled start takes its pin only from the
  // runner that still owns the row: the digest a foreign runner reports is that
  // runner's own platform build. Losing the mismatch guard would file a
  // wrong-architecture digest under the owning runner's account behind a
  // green suite.
  it('pins nothing on the stalled-start cold path when the runner no longer owns the box', async () => {
    const h = makePinService(null)
    h.boxRepository.findOne = jest.fn().mockResolvedValue({ ...box, runnerId: 'runner-2' })

    await h.service.handleJobCompletion(create(), digest)

    expect(h.curatedImagePins.remember).not.toHaveBeenCalled()
  })

  // A non-Error rejection exercises the String(error) arm of the failure log;
  // the completion itself must still apply.
  it('keeps the completion applied when the pin write rejects with a non-Error', async () => {
    const h = makePinService(box)
    h.curatedImagePins.remember = jest.fn().mockRejectedValue('redis down')

    await expect(h.service.handleJobCompletion(create(), digest)).resolves.toBeUndefined()

    expect(h.boxRepository.completeCreateBox).toHaveBeenCalledTimes(1)
  })

  // An unanswered pin write (Redis accepts the TCP connection but never
  // replies; maxRetriesPerRequest bounds reconnects, not elapsed time) must
  // not hold completion settlement: the pin is invoked detached, so a hung
  // write cannot keep the state-change lock or the compensation trigger from
  // running. Detaching it must stay the contract — re-awaiting this call
  // turns this test into a timeout.
  it('completes the job even when the pin write never settles', async () => {
    const h = makePinService(box)
    h.curatedImagePins.remember = jest.fn().mockReturnValue(new Promise(() => {}))

    await expect(h.service.handleJobCompletion(create(), digest)).resolves.toBeUndefined()

    expect(h.boxRepository.completeCreateBox).toHaveBeenCalledTimes(1)
  })
})
