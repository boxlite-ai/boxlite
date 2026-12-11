/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { QueryFailedError } from 'typeorm'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxManager } from './box.manager'
import { RunnerApiError } from '../errors/runner-api-error'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { BoxCreatedEvent } from '../events/box-create.event'
import { DONT_SYNC_AGAIN, SYNC_AGAIN } from './box-actions/box.action'

const BOX = {
  id: 'box-1',
  organizationId: 'org-1',
  image: 'quay.io/acme/app:v1',
  state: BoxState.CREATING,
  desiredState: BoxDesiredState.STARTED,
  runnerId: null,
}

function makeManager(startFailure: Error) {
  const boxRepository = {
    findWithCheckpointState: jest.fn().mockResolvedValue({ box: { ...BOX }, checkpointState: null }),
    updateWhere: jest.fn().mockResolvedValue(undefined),
  }
  const imagePullFailureService = { reasonFor: jest.fn().mockResolvedValue('explained') }
  const start = { run: jest.fn().mockRejectedValue(startFailure) }
  const destroy = { run: jest.fn().mockResolvedValue(DONT_SYNC_AGAIN) }
  const runnerService = { getRunnerApiVersion: jest.fn().mockResolvedValue('0') }
  const manager = new BoxManager(
    boxRepository as never,
    runnerService as never,
    {} as never,
    { lock: jest.fn().mockResolvedValue(true), unlock: jest.fn().mockResolvedValue(undefined) } as never,
    start as never,
    {} as never,
    destroy as never,
    imagePullFailureService as never,
    { get: () => undefined } as never,
  )
  return { manager, boxRepository, imagePullFailureService, start, destroy, runnerService }
}

describe('BoxManager sync errors', () => {
  it('does not start a replacement while checkpoint coordination owns the Box', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('must not start'))
    boxRepository.findWithCheckpointState.mockResolvedValue({
      box: { ...BOX },
      checkpointState: { boxId: BOX.id, activeJobId: 'checkpoint-job', sequence: 1 },
    } as never)
    await manager.syncInstanceState(BOX.id)
    expect(start.run).not.toHaveBeenCalled()
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  /**
   * A runner that pulls while it answers the create call, rather than in a
   * job, fails the call itself, and this is where that failure is recorded.
   * It gets the same explanation a failed job would.
   */
  it('records the explained reason when starting a box fails', async () => {
    const failure = 'failed to pull manifest [MANIFEST_UNKNOWN]: manifest unknown'
    const { manager, boxRepository, imagePullFailureService } = makeManager(new Error(failure))

    await manager.syncInstanceState(BOX.id)

    expect(imagePullFailureService.reasonFor).toHaveBeenCalledWith(expect.objectContaining({ id: BOX.id }), failure)
    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          state: BoxState.ERROR,
          errorReason: 'explained',
          failureCode: 'image_pull_failed',
        }),
      }),
    )
  })

  /**
   * The cause is taken from what the failure already says. A runner that could
   * not be reached, is not serving, or no longer holds the box is unavailable.
   * What else it answered is not guessed, and never inherits the cause of the
   * failure before it.
   */
  it.each([
    {
      name: 'could not be reached',
      failure: new RunnerApiError('connect ECONNREFUSED'),
      failureCode: 'engine_unavailable',
    },
    { name: 'is not serving', failure: new RunnerApiError('unavailable', 503), failureCode: 'engine_unavailable' },
    {
      name: 'no longer holds the box',
      failure: new RunnerApiError('box not found', 404),
      failureCode: 'engine_unavailable',
    },
    { name: 'failed inside', failure: new RunnerApiError('nil pointer', 500), failureCode: 'internal' },
    {
      name: 'rejected internal credentials',
      failure: new RunnerApiError('unauthorized', 401),
      failureCode: 'internal',
    },
    {
      name: 'had no control address',
      failure: new RunnerApiError('URL is required', undefined, 'config_error'),
      failureCode: 'internal',
    },
  ])('records a runner that $name', async ({ failure, failureCode }) => {
    const { manager, boxRepository, imagePullFailureService } = makeManager(failure)
    imagePullFailureService.reasonFor.mockImplementation(async (_box: unknown, reason: string) => reason)

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({ updateData: expect.objectContaining({ state: BoxState.ERROR, failureCode }) }),
    )
  })

  /**
   * A failure the control plane hit while reconciling — the transport or store
   * error answering the runner — is not a runner's recoverability claim: it is
   * recorded as the control plane's own words (`recoverable` false with
   * `runnerReported` false), and a CREATE_BOX job that still finishes outlives
   * the row — the completion cold path identifies it by `runnerReported`
   * false.
   */
  it('marks a control-plane sync failure with the control plane’s own words', async () => {
    const { manager, boxRepository } = makeManager(new Error('connect ECONNREFUSED 10.0.0.8:443'))

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          state: BoxState.ERROR,
          recoverable: false,
          runnerReported: false,
        }),
      }),
    )
  })

  it('keeps a runner-reported failure on the claim the runner itself recorded', async () => {
    const runnerFailure = Object.assign(new Error('ignored'), { recoverable: false, errorReason: 'runner said so' })
    const { manager, boxRepository } = makeManager(runnerFailure)

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          state: BoxState.ERROR,
          recoverable: false,
          runnerReported: true,
          errorReason: 'explained',
        }),
      }),
    )
  })

  it('keeps a runner’s JSON report on the claim it carried', async () => {
    const runnerFailure = new Error(JSON.stringify({ recoverable: true, errorReason: 'runner said retry me' }))
    const { manager, boxRepository } = makeManager(runnerFailure)

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          state: BoxState.ERROR,
          recoverable: true,
          runnerReported: true,
        }),
      }),
    )
  })

  // A gateway's JSON — anything that parses but is not a runner's
  // `{ recoverable, errorReason }` report — is control-plane words: it must
  // not inherit `recoverable` from nowhere nor look runner-reported, or the
  // completion cold path would treat the create as the runner's own failure.
  it('records a JSON body that is not a runner report as control-plane words', async () => {
    const { manager, boxRepository } = makeManager(new Error('{"error":"bad gateway"}'))

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.updateWhere).toHaveBeenCalledWith(
      BOX.id,
      expect.objectContaining({
        updateData: expect.objectContaining({
          state: BoxState.ERROR,
          recoverable: false,
          runnerReported: false,
        }),
      }),
    )
  })

  it('keeps database query parameters out of the final sync error log', async () => {
    const failure = new QueryFailedError(
      'INSERT INTO job VALUES (?)',
      ['do-not-log'],
      Object.assign(new Error('insert failed'), { code: '58000' }),
    )
    const { manager } = makeManager(failure)
    const log = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)

    try {
      await manager.syncInstanceState(BOX.id)
      const syncLog = log.mock.calls.find(
        ([first]) =>
          typeof first === 'object' && first !== null && 'event' in first && first.event === 'box.sync.failed',
      )
      expect(syncLog).toBeDefined()
      expect(JSON.stringify(log.mock.calls)).not.toContain('do-not-log')
      expect(JSON.stringify(log.mock.calls)).not.toContain('INSERT INTO job')
    } finally {
      log.mockRestore()
    }
  })

  /**
   * A fresh v2 CREATE_BOX job fences the committed snapshot in its INSERT, so
   * the manager does not need a separate live-row SELECT before the action.
   */
  it('passes a committed create snapshot to the job-fenced action without a fresh SELECT', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('must not start'))
    start.run.mockResolvedValue(DONT_SYNC_AGAIN)
    const box = { ...BOX, state: BoxState.UNKNOWN, desiredState: BoxDesiredState.STARTED, pending: true }
    const event = new BoxCreatedEvent(box as never, { checkpointState: null })

    await (manager as any).handleBoxCreatedEvent(event)

    expect(boxRepository.findWithCheckpointState).not.toHaveBeenCalled()
    expect(start.run).toHaveBeenCalledWith(box, expect.anything(), true)
  })

  /**
   * A competing commit (the speculative finalize moving updatedAt forward)
   * makes the job-fenced INSERT miss and reject with a conflict. Breaking
   * there leaves the Box without its job until the slow sync-states fallback,
   * so a fenced sync re-arms the action from the live row under the lock.
   */
  it('retries a job-fenced sync from the live row when the committed snapshot loses its race', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('unused'))
    const committed = { ...BOX, state: BoxState.UNKNOWN, desiredState: BoxDesiredState.STARTED, pending: true }
    const live = {
      ...committed,
      updatedAt: new Date('2026-12-10T00:00:01.000Z'),
      creationAdmission: BoxCreationAdmission.ADMITTED,
    }
    boxRepository.findWithCheckpointState.mockResolvedValue({ box: live, checkpointState: null })
    start.run.mockRejectedValueOnce(new BoxConflictError()).mockResolvedValueOnce(DONT_SYNC_AGAIN)
    const event = new BoxCreatedEvent(committed as never, { checkpointState: null })

    await (manager as any).handleBoxCreatedEvent(event)

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledTimes(1)
    expect(start.run).toHaveBeenCalledTimes(2)
    expect(start.run).toHaveBeenLastCalledWith(live, expect.anything(), true)
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  it('keeps breaking on a conflict from a sync without a job fence', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('unused'))
    start.run.mockRejectedValue(new BoxConflictError())

    await manager.syncInstanceState(BOX.id)

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledTimes(1)
    expect(start.run).toHaveBeenCalledTimes(1)
    expect(boxRepository.updateWhere).not.toHaveBeenCalled()
  })

  /** Only an UNKNOWN fresh create has a CREATE_BOX INSERT fence. */
  it('retains the live read for a committed create outside the UNKNOWN dispatch path', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('must not start'))
    const box = { ...BOX, state: BoxState.STOPPED, desiredState: BoxDesiredState.STARTED, pending: true }
    boxRepository.findWithCheckpointState.mockResolvedValue({
      box: { ...BOX, state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED, pending: true },
      checkpointState: null,
    })

    await (manager as any).handleBoxCreatedEvent(new BoxCreatedEvent(box as never, { checkpointState: null }))

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledWith(box.id)
    expect(start.run).not.toHaveBeenCalled()
  })

  it('keeps the fresh checkpoint read when a create event has no committed snapshot', async () => {
    const { manager, boxRepository, start } = makeManager(new Error('must not start'))
    start.run.mockResolvedValue(DONT_SYNC_AGAIN)
    const box = { ...BOX, state: BoxState.UNKNOWN, desiredState: BoxDesiredState.STARTED, pending: true }

    await (manager as any).handleBoxCreatedEvent(new BoxCreatedEvent(box as never))

    expect(boxRepository.findWithCheckpointState).toHaveBeenCalledWith(box.id)
  })

  it('passes a committed destroy snapshot to the job-fenced action without a fresh SELECT', async () => {
    const { manager, boxRepository, destroy } = makeManager(new Error('must not start'))
    const box = {
      ...BOX,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.DESTROYED,
      pending: true,
    }
    const event = new (BoxDestroyedEvent as any)(box, { checkpointState: null })

    await (manager as any).handleBoxDestroyedEvent(event)

    expect(boxRepository.findWithCheckpointState).not.toHaveBeenCalled()
    expect(destroy.run).toHaveBeenCalledWith(box, expect.anything(), true)
  })

  it('does not look up Runner apiVersion when a destroy action needs no more synchronization', async () => {
    const { manager, boxRepository, runnerService } = makeManager(new Error('must not start'))
    boxRepository.findWithCheckpointState.mockResolvedValue({
      box: {
        ...BOX,
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.DESTROYED,
        pending: true,
        runnerId: 'runner-1',
      },
      checkpointState: null,
    })

    await manager.syncInstanceState(BOX.id)

    expect(runnerService.getRunnerApiVersion).not.toHaveBeenCalled()
  })

  it('uses the apiVersion returned by destroy instead of querying Runner again', async () => {
    const { manager, boxRepository, destroy, runnerService } = makeManager(new Error('must not start'))
    boxRepository.findWithCheckpointState.mockResolvedValue({
      box: {
        ...BOX,
        state: BoxState.STOPPED,
        desiredState: BoxDesiredState.DESTROYED,
        pending: true,
        runnerId: 'runner-1',
      },
      checkpointState: null,
    })
    destroy.run
      .mockResolvedValueOnce({ syncState: SYNC_AGAIN, runnerApiVersion: '0' })
      .mockResolvedValueOnce(DONT_SYNC_AGAIN)

    await manager.syncInstanceState(BOX.id)

    expect(destroy.run).toHaveBeenCalledTimes(2)
    expect(runnerService.getRunnerApiVersion).not.toHaveBeenCalled()
  })
})
